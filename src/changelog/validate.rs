//! The validation rules over a package snapshot.
//!
//! SpecHasChangesFile, SubmissionCarriesEntry, SpecHasChangelog and
//! PatchesMentionedInChangelog are the `factory-auto` bot (`check_source.py`,
//! `detect_mentioned_patches`); EntrySequence, ChangesFileBelongsToPackage,
//! FilesReferencedInSpec and VersionTag the source validator service;
//! EntryNeedsDetail, LicenseMatchesSpec, ChangesFileFormat, BugReferences,
//! UpstreamReleases, EntryAuthorMatchesSubmitter, SpecChangeCoverage and
//! EntryClaimsMatchDiff the review-team rules. EntryNeedsDetail is a heuristic,
//! the rest are exact. UpstreamReleases is a port of the skill's
//! `changes-range.py`, simplified where the script prints an undated release as
//! `None`: here it prints `release`. Where a rule is already owned by the packaging
//! skill, the rule text here stays minimal and the skill file owns the detail:
//! format and content in `changelog-rules.md`, mechanics in
//! `changelog-entry.md`, the mechanical gates in `changes-lint.sh` /
//! `changes-guard.sh` / `changes-patches.sh` — the PatchesMentionedInChangelog,
//! ChangesFileFormat and BugReferences checks below are ports of those scripts,
//! simplified where the full script carries attribution logic no deterministic layer
//! needs (the simplifications are named at each check).
//!
//! A check that needs the target and has none is skipped with a
//! reason, never passed silently. A failed lookup (the target cannot
//! be read at all) is the caller's error, not a skip — see the CLI.

use crate::changelog::changes::{
    added_entry_spans, header_line_has_timestamp_shape, normalize_changes_content, parse_changes,
    ChangesFile, Entry,
};
use crate::changelog::spec::{parse_spec, source_value_matches, SpecInfo};
use crate::changelog::upstream::{Release, UpstreamReleases};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// One validation rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rule {
    SpecHasChangesFile,
    SubmissionCarriesEntry,
    SpecHasChangelog,
    PatchesMentionedInChangelog,
    EntrySequence,
    ChangesFileBelongsToPackage,
    FilesReferencedInSpec,
    VersionTag,
    EntryNeedsDetail,
    LicenseMatchesSpec,
    ChangesFileFormat,
    BugReferences,
    UpstreamReleases,
    EntryAuthorMatchesSubmitter,
    SpecChangeCoverage,
    EntryClaimsMatchDiff,
}

impl Rule {
    /// The id printed in findings (the descriptive rule name).
    pub fn id(self) -> &'static str {
        match self {
            Rule::SpecHasChangesFile => "SpecHasChangesFile",
            Rule::SubmissionCarriesEntry => "SubmissionCarriesEntry",
            Rule::SpecHasChangelog => "SpecHasChangelog",
            Rule::PatchesMentionedInChangelog => "PatchesMentionedInChangelog",
            Rule::EntrySequence => "EntrySequence",
            Rule::ChangesFileBelongsToPackage => "ChangesFileBelongsToPackage",
            Rule::FilesReferencedInSpec => "FilesReferencedInSpec",
            Rule::VersionTag => "VersionTag",
            Rule::EntryNeedsDetail => "EntryNeedsDetail",
            Rule::LicenseMatchesSpec => "LicenseMatchesSpec",
            Rule::ChangesFileFormat => "ChangesFileFormat",
            Rule::BugReferences => "BugReferences",
            Rule::UpstreamReleases => "UpstreamReleases",
            Rule::EntryAuthorMatchesSubmitter => "EntryAuthorMatchesSubmitter",
            Rule::SpecChangeCoverage => "SpecChangeCoverage",
            Rule::EntryClaimsMatchDiff => "EntryClaimsMatchDiff",
        }
    }
}

/// One finding: the rule, the file, the 1-based line (0 when the
/// finding is about the file as a whole), and the message. A
/// descending-order EntrySequence also carries the upper entry's header line
/// (`upper_line`); every other finding leaves it `None`, so the
/// gate reads the attribution structurally and never parses the
/// message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub rule: Rule,
    pub file: String,
    pub line: usize,
    pub message: String,
    /// For a descending-order EntrySequence finding, the header line of the
    /// upper entry of the pair — the entry the added entry is dated
    /// against. `None` for every other finding.
    pub upper_line: Option<usize>,
}

/// A rule that did not run, with the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    pub rule: Rule,
    pub reason: String,
}

/// The result of [`validate`].
#[derive(Debug, Clone, Default)]
pub struct ValidationReport {
    pub findings: Vec<Finding>,
    pub skipped: Vec<Skipped>,
}

impl ValidationReport {
    /// True when no rule failed.
    pub fn passed(&self) -> bool {
        self.findings.is_empty()
    }
}

/// A package directory: file name to text content. Content is
/// carried only for `.spec` and `.changes` files (UTF-8 lossy);
/// every other file maps to `""` — it is present by name only, which
/// is all FilesReferencedInSpec needs, and a source tarball is never read into memory
/// as text. Only top-level regular files; hidden files (`.`-prefixed)
/// are skipped by the directory reader.
#[derive(Debug, Clone, Default)]
pub struct PackageSnapshot {
    pub files: BTreeMap<String, String>,
}

impl PackageSnapshot {
    /// Read a directory into a snapshot.
    pub fn from_dir(dir: &std::path::Path) -> std::io::Result<Self> {
        let mut files = BTreeMap::new();
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            // Only .spec and .changes files are ever parsed; every
            // other file is needed by name alone (FilesReferencedInSpec), so its content
            // stays empty — a source tarball must not be read into
            // memory as text. A `.changes` file is normalized at
            // load (the whole-file normalization `generate --write`
            // applies), so ChangesFileFormat compares what the target holds after
            // that normalization instead of a lossy re-decode: a
            // Latin-1 entry and its UTF-8 twin read as the same
            // entry. A `.spec` file is UTF-8 and keeps the lossy
            // read.
            let content = if name.ends_with(".changes") {
                let bytes = std::fs::read(&path)?;
                normalize_changes_content(&bytes)
            } else if name.ends_with(".spec") {
                let bytes = std::fs::read(&path)?;
                String::from_utf8_lossy(&bytes).into_owned()
            } else {
                String::new()
            };
            files.insert(name, content);
        }
        Ok(PackageSnapshot { files })
    }

    pub fn spec_names(&self) -> Vec<&str> {
        self.files
            .keys()
            .filter(|name| name.ends_with(".spec"))
            .map(String::as_str)
            .collect()
    }

    pub fn changes_names(&self) -> Vec<&str> {
        self.files
            .keys()
            .filter(|name| name.ends_with(".changes"))
            .map(String::as_str)
            .collect()
    }
}

/// Options for [`validate`].
pub struct ValidateOptions<'a> {
    /// Newest N entries to lint for format (ChangesFileFormat), and the number of
    /// new entries the submission may carry vs the target. Default 1:
    /// one entry per SR.
    pub entries: usize,
    /// The extracted upstream NEWS section for the new version, when
    /// the tarball has one. `None` means no news was found — the EntryNeedsDetail
    /// finding then says nothing about upstream news, only that the
    /// entry carries no summary of the changes. Whether NEWS exists
    /// only changes the message, never whether the rule fires: the
    /// author, not NEWS, decides there is nothing to say.
    pub news_section: Option<&'a str>,
    /// The upstream release list for the UpstreamReleases rule, fetched by the
    /// caller. `None` means the caller did not fetch one — the rule
    /// is skipped with a reason, never passed silently.
    pub releases: Option<UpstreamReleases>,
    /// The resolved submitter identity (`Name <email>`) for the EntryAuthorMatchesSubmitter
    /// author check. `None` means no identity resolved — the rule
    /// is skipped with a reason, never passed silently.
    pub expected_author: Option<&'a str>,
    /// Ignored: the EntryNeedsDetail rule reads `news_section` only. Kept so code
    /// constructing this struct with the field keeps compiling.
    #[deprecated = "ignored; the EntryNeedsDetail rule reads `news_section` only"]
    pub tarball_present: bool,
    /// Ignored: the EntryNeedsDetail rule reads `news_section` only. Kept so code
    /// constructing this struct with the field keeps compiling.
    #[deprecated = "ignored; the EntryNeedsDetail rule reads `news_section` only"]
    pub news_lookup_failed: bool,
}

impl Default for ValidateOptions<'_> {
    fn default() -> Self {
        #[allow(deprecated)]
        ValidateOptions {
            entries: 1,
            news_section: None,
            releases: None,
            expected_author: None,
            tarball_present: false,
            news_lookup_failed: false,
        }
    }
}

struct Parsed {
    specs: BTreeMap<String, SpecInfo>,
    changes: BTreeMap<String, ChangesFile>,
}

fn parse_snapshot(snapshot: &PackageSnapshot) -> Parsed {
    let mut specs = BTreeMap::new();
    let mut changes = BTreeMap::new();
    for name in snapshot.spec_names() {
        specs.insert(name.to_string(), parse_spec(&snapshot.files[name]));
    }
    for name in snapshot.changes_names() {
        changes.insert(name.to_string(), parse_changes(&snapshot.files[name]));
    }
    Parsed { specs, changes }
}

fn stem<'a>(file: &'a str, suffix: &str) -> &'a str {
    file.strip_suffix(suffix).unwrap_or(file)
}

fn is_patch_file(name: &str) -> bool {
    name.ends_with(".patch") || name.ends_with(".diff") || name.ends_with(".dif")
}

/// The LCS table is capped: past this many cells the diff falls back
/// to a count-aware set diff (PatchesMentionedInChangelog only needs membership with
/// multiplicity, not hunk structure). A `.changes` file pair past
/// the cap is already absurd; the table would be O(n*m) time and
/// memory with no bound.
const MAX_LCS_CELLS: usize = 1_000_000;

/// Lines in `from` beyond their count in `to`, in `from` order:
/// each line appears `count(from) - count(to)` times (zero when `to`
/// has at least as many). The multiplicity-sensitive half of the
/// past-the-cap fallback for [`diff_added_removed`].
fn count_diff(from: &[String], to: &[String]) -> Vec<String> {
    let mut from_counts: HashMap<&str, usize> = HashMap::new();
    for line in from {
        *from_counts.entry(line.as_str()).or_default() += 1;
    }
    let mut to_counts: HashMap<&str, usize> = HashMap::new();
    for line in to {
        *to_counts.entry(line.as_str()).or_default() += 1;
    }
    let mut remaining: HashMap<&str, usize> = HashMap::new();
    for (line, count) in &from_counts {
        let in_to = to_counts.get(*line).copied().unwrap_or(0);
        if *count > in_to {
            remaining.insert(*line, *count - in_to);
        }
    }
    let mut out = Vec::new();
    for line in from {
        if let Some(left) = remaining.get_mut(line.as_str()) {
            if *left > 0 {
                *left -= 1;
                out.push(line.clone());
            }
        }
    }
    out
}

/// Line-based diff: the added lines (in `new` only) and the removed
/// lines (in `old` only), via a longest-common-subsequence table.
/// Only membership with multiplicity matters for PatchesMentionedInChangelog, not hunk
/// structure: a line twice in `new` and once in `old` is one
/// addition, and the fallback must match the LCS path there, or PatchesMentionedInChangelog
/// misfires on long-lived `.changes` files that reach the cap.
/// (The two paths still split whenever line order prevents matching
/// all shared copies — a pure reorder is the simplest case, but any
/// reorder mixed with additions or removals splits them too. The
/// fallback's set is always a subset of the LCS set, so past the cap
/// PatchesMentionedInChangelog can only gain findings, never lose them.)
fn diff_added_removed(old: &[String], new: &[String]) -> (Vec<String>, Vec<String>) {
    let n = old.len();
    let m = new.len();
    if n.saturating_mul(m) > MAX_LCS_CELLS {
        return (count_diff(new, old), count_diff(old, new));
    }
    let mut table = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            table[i][j] = if old[i] == new[j] {
                table[i + 1][j + 1] + 1
            } else {
                table[i + 1][j].max(table[i][j + 1])
            };
        }
    }
    let mut added = Vec::new();
    let mut removed = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if old[i] == new[j] {
            i += 1;
            j += 1;
        } else if table[i + 1][j] >= table[i][j + 1] {
            removed.push(old[i].clone());
            i += 1;
        } else {
            added.push(new[j].clone());
            j += 1;
        }
    }
    removed.extend_from_slice(&old[i..]);
    added.extend_from_slice(&new[j..]);
    (added, removed)
}

/// Case-insensitive substring search.
fn contains_ci(haystack: &str, needle: &str) -> bool {
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

/// The newest entry of a `.changes` file, if it has one.
fn newest_entry(file: &ChangesFile) -> Option<&Entry> {
    file.entries.first()
}

fn newest_timestamp(file: &ChangesFile) -> Option<i64> {
    newest_entry(file).and_then(|e| e.header.as_ref().map(|h| h.timestamp))
}

/// Validate a local package snapshot, optionally against the target
/// snapshot (the target project's current files). `None` as the
/// target means local-only mode: the target-relative rules are
/// skipped with a reason.
pub fn validate(
    local: &PackageSnapshot,
    target: Option<&PackageSnapshot>,
    options: &ValidateOptions,
) -> ValidationReport {
    let mut report = ValidationReport::default();
    let parsed = parse_snapshot(local);
    let target_parsed = target.map(parse_snapshot);
    let entries = options.entries.max(1);

    // The package names: spec `Name:` tags plus subpackages.
    let mut package_names: BTreeSet<String> = BTreeSet::new();
    for spec in parsed.specs.values() {
        if let Some(name) = &spec.name {
            package_names.insert(name.clone());
        }
        for sub in &spec.subpackages {
            package_names.insert(sub.clone());
        }
    }
    let source_values: BTreeSet<String> = parsed
        .specs
        .values()
        .flat_map(|spec| spec.sources.iter().cloned())
        .collect();

    // SpecHasChangesFile: every spec has a matching `<name>.changes` file.
    for spec_name in local.spec_names() {
        let wanted = format!("{}.changes", stem(spec_name, ".spec"));
        if !local.files.contains_key(&wanted) {
            report.findings.push(Finding {
                rule: Rule::SpecHasChangesFile,
                file: spec_name.to_string(),
                line: 0,
                upper_line: None,
                message: format!("no matching {wanted} file for this spec"),
            });
        }
    }

    // SpecHasChangelog: every spec contains a `%changelog` line. VersionTag: `Version:` is
    // present and a single token at line start.
    for (spec_name, spec) in &parsed.specs {
        if !spec.has_changelog {
            report.findings.push(Finding {
                rule: Rule::SpecHasChangelog,
                file: spec_name.clone(),
                line: 0,
                upper_line: None,
                message: "no %changelog line in this spec".to_string(),
            });
        }
        match &spec.version {
            None => report.findings.push(Finding {
                rule: Rule::VersionTag,
                file: spec_name.clone(),
                line: 0,
                upper_line: None,
                message: "no Version: tag at line start in this spec".to_string(),
            }),
            Some(version) if version.split_whitespace().count() != 1 => {
                report.findings.push(Finding {
                    rule: Rule::VersionTag,
                    file: spec_name.clone(),
                    line: 0,
                    upper_line: None,
                    message: format!("Version: {version:?} is not a single token"),
                });
            }
            _ => {}
        }
    }

    // ChangesFileBelongsToPackage: every `.changes` file matches a subpackage or is referenced
    // as a `Source:` in the spec. The Source: comparison is the FilesReferencedInSpec
    // glob (`%{...}` is a wildcard), over the value's basename, so a
    // macro or URL source exempts its `.changes` file too. The
    // package-name comparison is the same glob: a `Name:` built from
    // macros (a `_multibuild` flavor suffix, `%{origname}%{psuffix}`)
    // matches the `.changes` stem its macros expand to, and is never
    // failed over a macro the leaf cannot resolve — a macro-built
    // name wildcards, so ChangesFileBelongsToPackage cannot judge a stray `.changes` file for
    // such a package, and does not try.
    for changes_name in local.changes_names() {
        let name = stem(changes_name, ".changes");
        let named_as_source = source_values.iter().any(|value| {
            let base = value.rsplit('/').next().unwrap_or(value);
            source_value_matches(base, &format!("{name}.changes"))
                || source_value_matches(base, name)
        });
        let matches_package = package_names
            .iter()
            .any(|package| source_value_matches(package, name));
        if !matches_package && !named_as_source {
            report.findings.push(Finding {
                rule: Rule::ChangesFileBelongsToPackage,
                file: changes_name.to_string(),
                line: 0,
                upper_line: None,
                message: format!(
                    "{changes_name} matches no subpackage of the spec and is not a Source: in it"
                ),
            });
        }
    }

    // FilesReferencedInSpec: every file in the directory is referenced in the spec as a
    // source or a patch. The spec and `.changes` files are the
    // package itself; `_`-prefixed files are service/link state.
    let referenced: BTreeSet<&str> = parsed
        .specs
        .values()
        .flat_map(|spec| {
            spec.sources
                .iter()
                .chain(spec.patches.iter())
                .map(String::as_str)
        })
        .collect();
    for file in local.files.keys() {
        if file.ends_with(".spec")
            || file.ends_with(".changes")
            || file.starts_with('_')
            || file.starts_with('.')
        {
            continue;
        }
        let named = referenced
            .iter()
            .any(|value| source_value_matches(value, file));
        if !named {
            report.findings.push(Finding {
                rule: Rule::FilesReferencedInSpec,
                file: file.clone(),
                line: 0,
                upper_line: None,
                message: "file is in the package directory but referenced by no Source: or Patch: in the spec"
                    .to_string(),
            });
        }
    }

    // EntrySequence (file-global) and ChangesFileFormat (newest N entries, plus the file
    // ending), per `.changes` file.
    for (changes_name, file) in &parsed.changes {
        check_sequence(changes_name, file, &mut report);
        check_entry_format(changes_name, file, entries, &mut report);
        if let Some(text) = local.files.get(changes_name) {
            check_file_ending(changes_name, file, text, &mut report);
        }
    }

    // Target-relative rules. `target` and `target_parsed` are built
    // together, so the snapshot is present exactly when the parse is;
    // the match on the pair keeps that total instead of an expect in
    // a library path.
    match (target, target_parsed.as_ref()) {
        (None, _) | (_, None) => {
            for (rule, reason) in [
                (
                    Rule::SubmissionCarriesEntry,
                    "no target given — pass --target-project/--target-package to compare",
                ),
                (
                    Rule::PatchesMentionedInChangelog,
                    "no target given — pass --target-project/--target-package to compare",
                ),
                (
                    Rule::EntrySequence,
                    "no target given — the newest-entry-vs-target check did not run",
                ),
                (
                    Rule::ChangesFileFormat,
                    "no target given — the older-entries-unchanged check did not run",
                ),
                (
                    Rule::UpstreamReleases,
                    "no target given — pass --target-project/--target-package to compare",
                ),
                (
                    Rule::SpecChangeCoverage,
                    "no target given — pass --target-project/--target-package to compare",
                ),
                (
                    Rule::EntryClaimsMatchDiff,
                    "no target given — pass --target-project/--target-package to compare",
                ),
            ] {
                report.skipped.push(Skipped {
                    rule,
                    reason: reason.to_string(),
                });
            }
        }
        (Some(target_snapshot), Some(target_parsed)) => {
            check_target_rules(
                local,
                &parsed,
                target_snapshot,
                target_parsed,
                entries,
                &mut report,
            );
            check_spec_change_coverage(local, &parsed, target_snapshot, target_parsed, &mut report);
            check_entry_claims(local, &parsed, target_snapshot, target_parsed, &mut report);
            check_release_coverage(
                &parsed,
                target_snapshot,
                target_parsed,
                options.releases.as_ref(),
                &mut report,
            );
        }
    }

    // EntryAuthorMatchesSubmitter: the newest entry's author against the resolved
    // submitter identity. Without an identity the rule cannot run
    // — skipped with a reason, never passed silently.
    if options.expected_author.is_none() {
        report.skipped.push(Skipped {
            rule: Rule::EntryAuthorMatchesSubmitter,
            reason: "no submitter identity resolved — pass the resolved identity to compare the entry author against"
                .to_string(),
        });
    }

    // EntryNeedsDetail, LicenseMatchesSpec, BugReferences, EntryAuthorMatchesSubmitter: the newest entry of each `.changes` file —
    // the entry this submission adds.
    for (changes_name, file) in &parsed.changes {
        let Some(entry) = newest_entry(file) else {
            continue;
        };
        let spec_name = format!("{}.spec", stem(changes_name, ".changes"));
        let spec = parsed.specs.get(&spec_name);
        let target_spec = target_parsed
            .as_ref()
            .and_then(|parsed| parsed.specs.get(&spec_name));
        check_bare_update(changes_name, entry, spec, target_spec, options, &mut report);
        check_url_only_body(changes_name, entry, &mut report);
        if let Some(spec) = spec {
            check_license(changes_name, entry, spec, target_spec, &mut report);
        }
        check_bug_refs(changes_name, entry, &mut report);
        if let Some(expected) = options.expected_author {
            check_entry_author(changes_name, entry, expected, &mut report);
        }
    }

    report
}

/// EntrySequence: headers parse as `Day Mon DD HH:MM:SS UTC YYYY` and are
/// strictly descending; the duplicated-header pair (a full-timestamp
/// header followed by a short `* Day Mon DD YYYY Name` header for the
/// same entry, same date and author) is an invalid date the source
/// validator rejects. A body line that merely quotes a date is not
/// the pair: the date and the author must match the entry's header.
/// An unparsable header is a finding wherever it sits, newest or
/// old: the source validator reads the line after every separator
/// the same way, so tolerating an old foreign-style header here
/// would only move the refusal to the Factory submission. The
/// repair is the minimal edit to the old header (adding a missing
/// ` - ` separator, and a time where the header carries none) — a
/// sanctioned exception to leaving old entries alone.
fn check_sequence(changes_name: &str, file: &ChangesFile, report: &mut ValidationReport) {
    let mut last_timestamp: Option<(i64, usize)> = None;
    for entry in &file.entries {
        match &entry.header {
            None => report.findings.push(Finding {
                rule: Rule::EntrySequence,
                file: changes_name.to_string(),
                line: entry.header_line,
                upper_line: None,
                message: format!(
                    "header does not parse as 'Day Mon DD HH:MM:SS UTC YYYY - Name <email>': {} — the source validator rejects an unparsable header anywhere in the file, so repair this header instead of deleting the entry",
                    entry.header_raw.trim()
                ),
            }),
            Some(header) => {
                if let Some((prev, prev_line)) = last_timestamp {
                    if header.timestamp >= prev {
                        report.findings.push(Finding {
                            rule: Rule::EntrySequence,
                            file: changes_name.to_string(),
                            line: entry.header_line,
                            upper_line: Some(prev_line),
                            message: format!(
                                "entry headers are not strictly descending (this entry is not older than the one at line {prev_line})"
                            ),
                        });
                    }
                }
                last_timestamp = Some((header.timestamp, entry.header_line));
            }
        }
        // The duplicated-header pair: a short `* Day Mon DD YYYY
        // Name` header line inside the body, matching this entry's
        // full header (same date and author).
        let header = entry.header.as_ref();
        for (line_no, line) in entry.body_nonblank() {
            let trimmed = line.trim_start();
            if let Some(after) = trimmed.strip_prefix("* ") {
                let mut tokens = after.split_whitespace();
                let weekday = tokens.next().unwrap_or("");
                let month = tokens.next().unwrap_or("");
                let day: Result<u32, _> = tokens.next().unwrap_or("").parse();
                let year: Result<i32, _> = tokens.next().unwrap_or("").parse();
                let author = after
                    .split_whitespace()
                    .skip(4)
                    .collect::<Vec<_>>()
                    .join(" ");
                let is_pair = match (header, day, year) {
                    (Some(header), Ok(day), Ok(year)) => {
                        let months = [
                            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct",
                            "Nov", "Dec",
                        ];
                        header.weekday == weekday
                            && header
                                .month
                                .checked_sub(1)
                                .and_then(|index| months.get(index as usize))
                                .is_some_and(|name| *name == month)
                            && header.day == day
                            && header.year == year
                            && !author.is_empty()
                            && header.author.starts_with(&author)
                    }
                    _ => false,
                };
                if is_pair {
                    report.findings.push(Finding {
                        rule: Rule::EntrySequence,
                        file: changes_name.to_string(),
                        line: line_no,
                        upper_line: None,
                        message: "short '* Day Mon DD YYYY Name' header after a full-timestamp header — the duplicated-header pair the source validator rejects as an invalid date"
                            .to_string(),
                    });
                }
            }
        }
    }
}

/// Whether an EntrySequence finding refuses the submission, given the added-entry
/// spans of its file and the new text. A finding inside an added
/// span refuses. A descending-order EntrySequence refuses when the upper entry
/// of its pair is added — the finding carries that line
/// structurally (`upper_line`), never parsed out of its message, so
/// rewording the message cannot change the verdict. An
/// unparsable-header EntrySequence on an old line refuses when the header has
/// no timestamp shape. Which finding is an unparsable header is
/// read structurally too — the entry at the finding's line has no
/// parsed header — never out of the message, so rewording the
/// message cannot change the verdict either. Anything else is
/// frozen history. Without the new text there is nothing to
/// classify against, so the finding is not kept on this account;
/// an unreadable header line keeps the finding: the gate fails
/// closed, never open.
pub(crate) fn entry_sequence_finding_refuses(
    finding: &Finding,
    spans: &[(usize, usize)],
    new_text: Option<&str>,
) -> bool {
    if spans
        .iter()
        .any(|(lo, hi)| finding.line >= *lo && finding.line <= *hi)
    {
        return true;
    }
    // A descending-order EntrySequence is attributed to the lower entry's
    // header line, so when the added entry is the upper one — dated
    // older than the entry below it — the finding lands on the old
    // entry's line, outside all added spans. The finding carries
    // the upper entry's line; the finding refuses when that line
    // is added.
    if let Some(upper) = finding.upper_line {
        if spans.iter().any(|(lo, hi)| upper >= *lo && upper <= *hi) {
            return true;
        }
    }
    // An unparsable-header EntrySequence on an old line refuses when the
    // header has no timestamp shape: a foreign-style header the
    // source validator cannot read, whose minimal repair is
    // sanctioned — unlike a timestamp-shaped header with a known
    // non-UTC zone (CET/CEST), which is frozen history. The
    // finding is classified structurally — the entry at its line
    // has no parsed header — never out of its message, so
    // rewording the message cannot change the verdict. The shape
    // is read off the new header line. A line that cannot be read
    // keeps the finding: the gate fails closed, never open.
    // Without the new text there is nothing to classify against,
    // so the finding is not kept on this account.
    let Some(text) = new_text else {
        return false;
    };
    let unparsable_header = parse_changes(text)
        .entries
        .iter()
        .any(|entry| entry.header_line == finding.line && entry.header.is_none());
    if !unparsable_header {
        return false;
    }
    match finding
        .line
        .checked_sub(1)
        .and_then(|index| text.lines().nth(index))
    {
        Some(header) => !header_line_has_timestamp_shape(header),
        None => true,
    }
}

/// One local `.changes` file's place in the submission: the spans
/// of the entries it adds over the target, plus whether it has any
/// parsable entries left to span-check against. A file identical
/// to the target has no scope and contributes nothing; a file that
/// differs is in the submission even when it adds no entry —
/// entries removed — and a file the target lacks is the submission
/// whole, even with no parsable entries.
struct SubmissionScope {
    /// Line spans of the added entries; the whole file when the
    /// target has no such file.
    spans: Vec<(usize, usize)>,
    /// The local file has no parsable entries: there is no entry
    /// structure to span-check against, so a line-attributed
    /// finding describes the file as the submission left it.
    no_entries: bool,
}

/// Scope a validation report to the submission: keep only the
/// findings the local snapshot's diff over the target snapshot is
/// responsible for. A `.changes` file the submission does not
/// touch contributes no findings. A file it touches keeps its
/// file-level findings (entries removed, too many new entries, an
/// empty file) and the line-attributed findings inside its added
/// entry spans — a format lint on an old entry is frozen history,
/// even when `--entries` lints it. An EntrySequence finding in an old entry
/// is kept only when `entry_sequence_finding_refuses` says the submission is
/// responsible (inside an added span, the upper entry of a
/// descending pair, or a foreign-style header with no timestamp
/// shape). A file the target lacks is the submission whole, even
/// with no parsable entries, so its empty-file/first-line findings
/// survive. A file the submission deletes counts as touched too:
/// the report names the deletion (SpecHasChangesFile) instead of passing silently.
/// Spec-file findings (SpecHasChangesFile/SpecHasChangelog/ChangesFileBelongsToPackage/FilesReferencedInSpec/VersionTag) cannot be
/// span-checked; they belong to the submission when it touches a
/// `.changes` file. SubmissionCarriesEntry and PatchesMentionedInChangelog are submission-level findings,
/// computed from the local/target comparison itself, so scoping
/// never drops them: SubmissionCarriesEntry is the report that the submission is
/// empty, PatchesMentionedInChangelog that a patch changed without a changelog mention.
/// Old entries change only through the whole-file normalization,
/// which already ran on the snapshots, so a unicode-converted old
/// entry matches its target twin and is not added.
pub(crate) fn scope_to_submission(
    mut report: ValidationReport,
    local: &PackageSnapshot,
    target: Option<&PackageSnapshot>,
) -> ValidationReport {
    // The scope per local `.changes` file, against the target's
    // copy of the file. A file identical to the target has no
    // scope; a file the target lacks is the submission whole.
    let mut scopes: HashMap<&str, SubmissionScope> = HashMap::new();
    for name in local.changes_names() {
        let local_text = &local.files[name];
        let target_text = target.and_then(|t| t.files.get(name)).map(String::as_str);
        let new_file = target_text.is_none();
        if !new_file && Some(local_text.as_str()) == target_text {
            continue;
        }
        let spans = if new_file {
            vec![(0, usize::MAX)]
        } else {
            added_entry_spans(local_text, target_text)
        };
        let no_entries = parse_changes(local_text).entries.is_empty();
        scopes.insert(name, SubmissionScope { spans, no_entries });
    }
    // A `.changes` file the target has and local lacks was
    // deleted by the submission: it touches the submission even
    // though no local file carries a scope for it.
    let any_touched = !scopes.is_empty()
        || target.is_some_and(|t| {
            t.changes_names()
                .iter()
                .any(|name| !local.files.contains_key(*name))
        });
    report.findings.retain(|finding| {
        // SubmissionCarriesEntry and PatchesMentionedInChangelog are submission-level findings, computed from
        // the local/target comparison itself: SubmissionCarriesEntry fires only when
        // no `.changes` file differs, PatchesMentionedInChangelog when a patch changes
        // without a changelog mention. Neither belongs to one
        // file's added entries, so scoping never drops them.
        if finding.rule == Rule::SubmissionCarriesEntry
            || finding.rule == Rule::PatchesMentionedInChangelog
        {
            return true;
        }
        let Some(scope) = scopes.get(finding.file.as_str()) else {
            // No scope for this file: a `.changes` file the
            // submission does not touch contributes nothing, while
            // a spec or other file belongs to the submission when
            // it touches any `.changes` file. ChangesFileBelongsToPackage is a spec-file
            // finding by rule even though its file is a `.changes`
            // name, so it is kept on the same terms.
            return (!finding.file.ends_with(".changes")
                || finding.rule == Rule::ChangesFileBelongsToPackage)
                && any_touched;
        };
        if finding.rule == Rule::EntrySequence {
            let text = local.files.get(finding.file.as_str()).map(String::as_str);
            return entry_sequence_finding_refuses(finding, &scope.spans, text);
        }
        if finding.line == 0 {
            // A file-level finding (entries removed, too many new
            // entries, an empty file): the file is touched, so the
            // submission owns it.
            return true;
        }
        // A line-attributed finding belongs to the submission when
        // its line sits in an added span — or when the file has no
        // parsable entries left, so there is no entry structure
        // to span-check against and the line describes the file as
        // the submission left it.
        scope.no_entries
            || scope
                .spans
                .iter()
                .any(|(lo, hi)| finding.line >= *lo && finding.line <= *hi)
    });
    report
}

/// The entry-length ceiling (non-blank body lines): the skill's
/// summarise-every-bump rule caps an entry at ~20 lines.
const MAX_ENTRY_BODY_LINES: usize = 20;

/// ChangesFileFormat, newest N entries: the format port of `changes-lint.sh`
/// (separators, blank lines, bullets, line length, author form, no
/// request/staging/status mentions). Historical entries are out of
/// scope, as in the script — except the blank line closing the newest
/// entry, which sits on the boundary and is checked.
fn check_entry_format(
    changes_name: &str,
    file: &ChangesFile,
    entries: usize,
    report: &mut ValidationReport,
) {
    if file.entries.is_empty() {
        if file.lines.is_empty() {
            report.findings.push(Finding {
                rule: Rule::ChangesFileFormat,
                file: changes_name.to_string(),
                line: 0,
                upper_line: None,
                message: "empty .changes file — a submission carries an entry".to_string(),
            });
        } else {
            report.findings.push(Finding {
                rule: Rule::ChangesFileFormat,
                file: changes_name.to_string(),
                line: 1,
                upper_line: None,
                message: "first line is not a separator".to_string(),
            });
        }
        return;
    }
    for (k, entry) in file.entries.iter().take(entries).enumerate() {
        // Separator dash count.
        let sep = &file.lines[entry.separator_line - 1];
        if sep.len() != 67 || !sep.chars().all(|c| c == '-') {
            report.findings.push(Finding {
                rule: Rule::ChangesFileFormat,
                file: changes_name.to_string(),
                line: entry.separator_line,
                upper_line: None,
                message: format!(
                    "separator is {} dashes, must be exactly 67",
                    sep.trim_end().len()
                ),
            });
        }
        // Blank line after the header; a body of blank lines only is no body at all.
        if entry.body_nonblank().is_empty() {
            report.findings.push(Finding {
                rule: Rule::ChangesFileFormat,
                file: changes_name.to_string(),
                line: entry.header_line,
                upper_line: None,
                message: "entry has no body — describe the change".to_string(),
            });
        } else if let Some((_, first)) = entry.body.first() {
            if !first.trim().is_empty() {
                report.findings.push(Finding {
                    rule: Rule::ChangesFileFormat,
                    file: changes_name.to_string(),
                    line: entry.header_line + 1,
                    upper_line: None,
                    message: "missing blank line after the entry header".to_string(),
                });
            }
        }
        // Entry length: the skill's summarise-every-bump rule caps
        // an entry at ~20 lines. Non-blank body lines are the
        // content; blank lines are not counted.
        let body_lines = entry.body_nonblank().len();
        if body_lines > MAX_ENTRY_BODY_LINES {
            report.findings.push(Finding {
                rule: Rule::ChangesFileFormat,
                file: changes_name.to_string(),
                line: entry.header_line,
                upper_line: None,
                message: format!(
                    "entry has {body_lines} non-blank body lines, over the ~20-line ceiling — summarise the changes instead of listing every item"
                ),
            });
        }
        // Blank line before the next separator (the boundary after
        // the newest entry is in scope even when the next entry is
        // not linted).
        let next_sep = file.entries.get(k + 1).map(|e| e.separator_line);
        if let Some(next_sep) = next_sep {
            if next_sep >= 2 {
                let before = &file.lines[next_sep - 2];
                if !before.trim().is_empty() {
                    report.findings.push(Finding {
                        rule: Rule::ChangesFileFormat,
                        file: changes_name.to_string(),
                        line: next_sep - 1,
                        upper_line: None,
                        message: "missing blank line before the separator".to_string(),
                    });
                }
            }
        }
        // Author form: the date part is EntrySequence's; the `Name <email>`
        // form is ChangesFileFormat's.
        if let Some(header) = &entry.header {
            if !header.author_is_full_form() {
                report.findings.push(Finding {
                    rule: Rule::ChangesFileFormat,
                    file: changes_name.to_string(),
                    line: entry.header_line,
                    upper_line: None,
                    message: format!(
                        "bare email in author field — use 'Name <email>', not '{}'",
                        header.author
                    ),
                });
            }
            // Day form: the canonical header writes the day
            // space-padded (`Jul  9`, as `generate` writes it); a
            // zero-padded day (`Jul 09`) is a ChangesFileFormat finding on the
            // newest entries only — old entries are never rewritten.
            if header.day_zero_padded {
                report.findings.push(Finding {
                    rule: Rule::ChangesFileFormat,
                    file: changes_name.to_string(),
                    line: entry.header_line,
                    upper_line: None,
                    message: "header day is zero-padded — use the space-padded form ('Jul  9', not 'Jul 09') the generator writes"
                        .to_string(),
                });
            }
        }
        // Body lines: bullets or continuations, no trailing
        // whitespace, wrapped at 67. Bullet levels are the `.changes`
        // convention: `- ` at indent 0, `* ` nested at indent 2
        // under it. `last_bullet` tracks the nearest valid bullet
        // (level, indent); an invalid bullet never becomes a parent,
        // so one bad bullet does not cascade onto the next.
        let mut last_bullet: Option<(u8, usize)> = None;
        for (line_no, line) in &entry.body {
            if line != &line.trim_end().to_string() {
                report.findings.push(Finding {
                    rule: Rule::ChangesFileFormat,
                    file: changes_name.to_string(),
                    line: *line_no,
                    upper_line: None,
                    message: "trailing whitespace".to_string(),
                });
            }
            if line.trim().is_empty() {
                continue;
            }
            let trimmed = line.trim_start();
            let indent = line.len() - trimmed.len();
            if trimmed.starts_with("+ ") {
                report.findings.push(Finding {
                    rule: Rule::ChangesFileFormat,
                    file: changes_name.to_string(),
                    line: *line_no,
                    upper_line: None,
                    message: "third-level '+' bullet — use '-' for the first level and '*' for the second only"
                        .to_string(),
                });
            } else if trimmed.starts_with("- ") {
                if indent == 0 {
                    last_bullet = Some((0, 0));
                } else {
                    report.findings.push(Finding {
                        rule: Rule::ChangesFileFormat,
                        file: changes_name.to_string(),
                        line: *line_no,
                        upper_line: None,
                        message: format!(
                            "first-level '-' bullet is indented (indent {indent}) — top-level bullets start at column 0"
                        ),
                    });
                }
            } else if trimmed.starts_with("* ") {
                match last_bullet {
                    Some((0, 0)) | Some((1, 2)) if indent == 2 => {
                        last_bullet = Some((1, 2));
                    }
                    _ => {
                        let message = if indent == 0 {
                            "'*' bullet at the top level — use '-' for the first level and '*' only nested under it"
                                .to_string()
                        } else if last_bullet.is_none() {
                            "second-level '*' bullet has no '-' bullet above it".to_string()
                        } else {
                            "second-level '*' bullet must sit at indent 2 under a '-' bullet"
                                .to_string()
                        };
                        report.findings.push(Finding {
                            rule: Rule::ChangesFileFormat,
                            file: changes_name.to_string(),
                            line: *line_no,
                            upper_line: None,
                            message,
                        });
                    }
                }
            } else if indent == 0 && !line.starts_with('\t') {
                report.findings.push(Finding {
                    rule: Rule::ChangesFileFormat,
                    file: changes_name.to_string(),
                    line: *line_no,
                    upper_line: None,
                    message: format!(
                        "top-level line is neither bullet nor continuation: {:?}",
                        line.chars().take(50).collect::<String>()
                    ),
                });
            }
            // Line length: a word too long for 67 excuses the line
            // only when it is all of it.
            if line.chars().count() > 67 {
                let words: Vec<&str> = line.split_whitespace().collect();
                let lead = indent
                    + if words.first().is_some_and(|w| ["-", "*", "+"].contains(w)) {
                        2
                    } else {
                        0
                    };
                let text = if words.first().is_some_and(|w| ["-", "*", "+"].contains(w)) {
                    &words[1..]
                } else {
                    &words[..]
                };
                let single_long_word = text.len() == 1 && text[0].chars().count() + lead > 67;
                if !single_long_word {
                    report.findings.push(Finding {
                        rule: Rule::ChangesFileFormat,
                        file: changes_name.to_string(),
                        line: *line_no,
                        upper_line: None,
                        message: format!(
                            "line is {} characters: wrap it at 67, the .changes convention",
                            line.chars().count()
                        ),
                    });
                }
            }
        }
        // No request numbers, staging orders, review status, or
        // branch/scratch-project names in the entry: those go in
        // the SR message, not in the shipped file.
        for (line_no, text) in entry.body_nonblank() {
            if names_request(text) {
                report.findings.push(Finding {
                    rule: Rule::ChangesFileFormat,
                    file: changes_name.to_string(),
                    line: line_no,
                    upper_line: None,
                    message: "bullet names a submit request or a staging order — put it in the SR message, not in .changes"
                        .to_string(),
                });
            } else if mentions_review_status(text) {
                report.findings.push(Finding {
                    rule: Rule::ChangesFileFormat,
                    file: changes_name.to_string(),
                    line: line_no,
                    upper_line: None,
                    message: "bullet reports submission or review status — that goes in the SR message, not in .changes, which ships in the RPM"
                        .to_string(),
                });
            } else if let Some(project) = names_branch_project(text) {
                report.findings.push(Finding {
                    rule: Rule::ChangesFileFormat,
                    file: changes_name.to_string(),
                    line: line_no,
                    upper_line: None,
                    message: format!(
                        "bullet names a branch or scratch project ({project}) — put it in the SR message, not in .changes, which ships in the RPM"
                    ),
                });
            }
        }
    }
}

/// A bullet names a branch or scratch project: a `home:` project
/// path (`home:user:branches:...`, or a bare `home:user` scratch
/// project) or any `:branches:` project. The entry ships in the
/// RPM and outlives the branch, so the name goes in the SR message,
/// not in `.changes`. Returns the project name as written.
fn names_branch_project(text: &str) -> Option<String> {
    for token in text.split_whitespace() {
        let token = token
            .trim_matches(|c: char| matches!(c, '(' | ')' | '<' | '>' | '"' | '\'' | ',' | ';'));
        let token = token.trim_end_matches('.');
        let lower = token.to_lowercase();
        if (lower.starts_with("home:") && lower.len() > "home:".len())
            || lower.contains(":branches:")
        {
            return Some(token.to_string());
        }
    }
    None
}

/// A bullet names an OBS request (`sr#N`, `SR N`, `rq N`,
/// `request #N` with 6+ digits — upstream "pull request #N" excepted)
/// or a staging order (`lands after`, `stage together`).
fn names_request(text: &str) -> bool {
    let lower = text.to_lowercase();
    if contains_ci(&lower, "lands after")
        || contains_ci(&lower, "lands before")
        || contains_ci(&lower, "landing after")
        || contains_ci(&lower, "stage together")
        || contains_ci(&lower, "stages together")
        || contains_ci(&lower, "staged together")
        || contains_ci(&lower, "goes in after")
        || contains_ci(&lower, "goes in before")
    {
        return true;
    }
    // `sr#123456` / `SR 123456` / `rq 123456` / `request #123456`.
    let bytes = lower.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &lower[i..];
        let (prefix, advance) = if rest.starts_with("sr#")
            || rest.starts_with("sr ")
            || rest.starts_with("rq#")
            || rest.starts_with("rq ")
        {
            (true, 3)
        } else if rest.starts_with("request #") {
            (true, 9)
        } else if rest.starts_with("request ") {
            (true, 8)
        } else {
            (false, 1)
        };
        if prefix {
            let digits: String = rest[advance..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            // "pull request #N" is upstream's, not OBS's.
            let before = lower[..i].trim_end();
            let upstream = before.ends_with("pull") || before.ends_with("merge");
            if digits.len() >= 6 && !upstream {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn mentions_review_status(text: &str) -> bool {
    contains_ci(text, "factory-auto")
        || contains_ci(text, "source validator")
        || contains_ci(text, "source-validator")
        || contains_ci(text, "source_url validation")
        || contains_ci(text, "factory forward")
        || contains_ci(text, "forwarded to factory")
        || contains_ci(text, "forwarding to factory")
}

/// SubmissionCarriesEntry, PatchesMentionedInChangelog, EntrySequence-target, ChangesFileFormat-old-entries, and the entry count — the
/// rules that compare the local snapshot against the target.
#[allow(clippy::too_many_arguments)]
fn check_target_rules(
    local: &PackageSnapshot,
    parsed: &Parsed,
    target: &PackageSnapshot,
    target_parsed: &Parsed,
    entries: usize,
    report: &mut ValidationReport,
) {
    // SubmissionCarriesEntry: at least one `.changes` file differs from the target
    // (byte-compare; a new or deleted file counts as changed).
    let mut any_changes_differs = false;
    let mut all_changes: BTreeSet<&str> = BTreeSet::new();
    all_changes.extend(local.changes_names());
    all_changes.extend(target.changes_names());
    for name in &all_changes {
        let local_text = local.files.get(*name);
        let target_text = target.files.get(*name);
        if local_text != target_text {
            any_changes_differs = true;
        }
    }
    if !any_changes_differs {
        report.findings.push(Finding {
            rule: Rule::SubmissionCarriesEntry,
            file: local
                .changes_names()
                .first()
                .copied()
                .map(str::to_string)
                .or_else(|| {
                    local
                        .spec_names()
                        .first()
                        .map(|spec| format!("{}.changes", stem(spec, ".spec")))
                })
                .unwrap_or_default(),
            line: 0,
            upper_line: None,
            message:
                "no .changes file differs from the target — every submit request carries an entry"
                    .to_string(),
        });
    }

    // The target package does not exist at all: a new package, and
    // the diff-based rules have nothing to compare against.
    let target_exists = !target.files.is_empty();
    if !target_exists {
        for (rule, reason) in [
            (
                Rule::PatchesMentionedInChangelog,
                "target package does not exist (new package) — factory-auto skips this check",
            ),
            (
                Rule::EntrySequence,
                "target package does not exist (new package) — no target newest entry",
            ),
            (
                Rule::ChangesFileFormat,
                "target package does not exist (new package) — no older entries to compare",
            ),
        ] {
            report.skipped.push(Skipped {
                rule,
                reason: reason.to_string(),
            });
        }
        return;
    }

    // PatchesMentionedInChangelog: every patch added or removed appears as a substring in an
    // added or removed line of the `.changes` diff. Exempt when the
    // filename appears as a `Source:` value in either spec. This is
    // the `changes-patches.sh` algorithm against the target
    // snapshot (not the checkout's last commit).
    let old_patches: BTreeSet<&str> = target
        .files
        .keys()
        .filter(|name| is_patch_file(name))
        .map(String::as_str)
        .collect();
    let new_patches: BTreeSet<&str> = local
        .files
        .keys()
        .filter(|name| is_patch_file(name))
        .map(String::as_str)
        .collect();
    let mut to_mention: BTreeMap<&str, &str> = BTreeMap::new();
    for patch in old_patches.difference(&new_patches) {
        to_mention.insert(patch, "deleted");
    }
    for patch in new_patches.difference(&old_patches) {
        to_mention.insert(patch, "added");
    }
    if !to_mention.is_empty() {
        // The +/- lines of the `.changes` diffs.
        let mut plus_minus: Vec<String> = Vec::new();
        let mut all_changes: BTreeSet<&str> = BTreeSet::new();
        all_changes.extend(local.changes_names());
        all_changes.extend(target.changes_names());
        for name in &all_changes {
            let old_lines: Vec<String> = target
                .files
                .get(*name)
                .map(|text| text.lines().map(str::to_string).collect())
                .unwrap_or_default();
            let new_lines: Vec<String> = local
                .files
                .get(*name)
                .map(|text| text.lines().map(str::to_string).collect())
                .unwrap_or_default();
            let (added, removed) = diff_added_removed(&old_lines, &new_lines);
            plus_minus.extend(added.into_iter().map(|line| line.trim().to_string()));
            plus_minus.extend(removed.into_iter().map(|line| line.trim().to_string()));
        }
        for patch in to_mention.keys() {
            if !plus_minus.iter().any(|line| line.contains(patch)) {
                let verb = if to_mention[patch] == "added" {
                    "added"
                } else {
                    "deleted"
                };
                let noun = if to_mention[patch] == "added" {
                    "addition"
                } else {
                    "removal"
                };
                // The Source: exemption (either spec): exact
                // equality with the `Source:` value, like
                // factory-auto (`check_source.py`,
                // `detect_mentioned_patches`) and the skill's
                // `changes-patches.sh`. A patch carried as a macro
                // or URL source is NOT exempt: the bot declines
                // it, so the validator flags it too.
                let exempt = parsed
                    .specs
                    .values()
                    .chain(target_parsed.specs.values())
                    .flat_map(|spec| spec.sources.iter())
                    .any(|value| value.trim() == *patch);
                if !exempt {
                    let glued: String = plus_minus.concat();
                    let spaced: String = plus_minus.join(" ");
                    let hint = if glued.contains(patch) || spaced.contains(patch) {
                        " (it is there, but wrapped across lines — keep the filename on one line)"
                    } else {
                        ""
                    };
                    report.findings.push(Finding {
                        rule: Rule::PatchesMentionedInChangelog,
                        file: local
                            .changes_names()
                            .first()
                            .copied()
                            .unwrap_or("")
                            .to_string(),
                        line: 0,
                        upper_line: None,
                        message: format!(
                            "A patch ({patch}) is being {verb} without this {noun} being mentioned in the changelog.{hint}"
                        ),
                    });
                }
            }
        }
    }

    // EntrySequence target-relative: the newest local entry must be newer than
    // the target's newest entry; a stale-base filing surfaces as a
    // sequence failure, and re-filing is the fix.
    for (name, file) in &parsed.changes {
        let Some(local_newest) = newest_timestamp(file) else {
            continue;
        };
        if let Some(target_file) = target_parsed.changes.get(name) {
            if let Some(target_newest) = newest_timestamp(target_file) {
                if local_newest <= target_newest {
                    report.findings.push(Finding {
                        rule: Rule::EntrySequence,
                        file: name.clone(),
                        line: file.entries.first().map(|e| e.header_line).unwrap_or(1),
                        upper_line: None,
                        message: "newest local entry is not newer than the target's newest entry — re-file against the current target"
                            .to_string(),
                    });
                }
            }
        }
    }

    // ChangesFileFormat: the number of new entries, and the older entries
    // identical to the target's up to the whole-file normalization
    // `generate --write` applies. Sanctioned exceptions (a typo
    // fix, an added bug reference, a header the validator itself
    // rejects) are for the human to judge — the finding names them.
    for (name, file) in &parsed.changes {
        let Some(target_file) = target_parsed.changes.get(name) else {
            continue;
        };
        let local_count = file.entries.len();
        let target_count = target_file.entries.len();
        if local_count < target_count {
            report.findings.push(Finding {
                rule: Rule::ChangesFileFormat,
                file: name.clone(),
                line: 0,
                upper_line: None,
                message: format!(
                    "entries removed vs the target ({local_count} local, {target_count} target) — never alter or delete a previous entry"
                ),
            });
            continue;
        }
        let new_entries = local_count - target_count;
        if new_entries > entries {
            report.findings.push(Finding {
                rule: Rule::ChangesFileFormat,
                file: name.clone(),
                line: 0,
                upper_line: None,
                message: format!(
                    "{new_entries} new entries vs the target, expected at most {entries} — fold a fix-up into the top entry (one entry per SR); pass --entries {new_entries} for deliberate per-version entries"
                ),
            });
        }
        for (i, old_entry) in file.entries.iter().skip(new_entries).enumerate() {
            let target_entry = &target_file.entries[i];
            // Older entries are compared after the whole-file
            // normalization: a difference in trailing whitespace,
            // CRLF→LF, or a legacy encoding is the sanctioned
            // rewrite, not an altered entry. (The
            // snapshots already arrive normalized at load; this
            // stays so the comparison does not depend on that.)
            let local = normalize_changes_content(old_entry.raw(&file.lines).as_bytes());
            let target = normalize_changes_content(target_entry.raw(&target_file.lines).as_bytes());
            // The file's last entry also carries the end of the
            // file: `generate --write` drops trailing blank lines,
            // so trimming the target's trailing blank line is the
            // sanctioned repair, not an altered entry — the last
            // entry compares with the trailing newlines stripped
            // on both sides.
            let same = if i + 1 == target_count {
                local.trim_end_matches('\n') == target.trim_end_matches('\n')
            } else {
                local == target
            };
            if !same {
                report.findings.push(Finding {
                    rule: Rule::ChangesFileFormat,
                    file: name.clone(),
                    line: old_entry.separator_line,
                    upper_line: None,
                    message: "an older entry differs from the target beyond the whole-file normalization `generate --write` applies — never alter a previous entry (sanctioned exceptions only: a typo fix, an added bug reference, or a header the source validator itself rejects)"
                        .to_string(),
                });
                break;
            }
        }
    }
}

/// SpecChangeCoverage — spec-change coverage (target only): a spec change that
/// alters the built package needs coverage in the new entries.
/// The version bump itself is the coverage for a version change,
/// so the check runs only when the `Version:` tag is unchanged —
/// the spec-only change: a `Requires:`/`BuildRequires:` floor, a
/// `%check` section, or `baselibs.conf`. Patches are PatchesMentionedInChangelog's, the
/// license is LicenseMatchesSpec's, the version is UpstreamReleases's. A change is covered when
/// the new entries name the dependency, the `%check` section, or
/// `baselibs.conf` — or name dependencies, checks, or 32-bit
/// libraries generically. `baselibs.conf` is compared by presence
/// only: the snapshot carries other files by name, never content,
/// so a modified `baselibs.conf` with the same name is invisible
/// here. A pair with no new entries is skipped silently: SubmissionCarriesEntry
/// already reports the missing entry.
fn check_spec_change_coverage(
    local: &PackageSnapshot,
    parsed: &Parsed,
    target: &PackageSnapshot,
    target_parsed: &Parsed,
    report: &mut ValidationReport,
) {
    if target.files.is_empty() {
        report.skipped.push(Skipped {
            rule: Rule::SpecChangeCoverage,
            reason: "target package does not exist (new package) — no spec diff to cover"
                .to_string(),
        });
        return;
    }
    let mut any_pair = false;
    // `baselibs.conf` is a package-level fact, not a per-file one:
    // its presence check runs once over all new entries' bodies,
    // or a package with several .changes files reports it twice.
    let mut baselibs_texts: Vec<String> = Vec::new();
    let mut baselibs_loc: Option<(String, usize)> = None;
    for (name, file) in &parsed.changes {
        let Some(target_file) = target_parsed.changes.get(name) else {
            continue;
        };
        let stem = name.strip_suffix(".changes").unwrap_or(name);
        let spec_name = format!("{stem}.spec");
        let (Some(spec), Some(target_spec)) = (
            parsed.specs.get(&spec_name),
            target_parsed.specs.get(&spec_name),
        ) else {
            continue;
        };
        any_pair = true;
        if file.entries.len() <= target_file.entries.len() {
            continue;
        }
        if spec.version != target_spec.version {
            continue;
        }
        let new_entries: Vec<&Entry> = file
            .entries
            .iter()
            .take(file.entries.len() - target_file.entries.len())
            .collect();
        let text = entries_body_text(&new_entries).to_lowercase();
        let line = new_entries.first().map(|e| e.header_line).unwrap_or(1);
        baselibs_texts.push(text.clone());
        if baselibs_loc.is_none() {
            baselibs_loc = Some((name.clone(), line));
        }
        let mut flag = |message: String| {
            report.findings.push(Finding {
                rule: Rule::SpecChangeCoverage,
                file: name.clone(),
                line,
                upper_line: None,
                message,
            });
        };
        for (label, local_values, target_values) in [
            ("Requires", &spec.requires, &target_spec.requires),
            (
                "BuildRequires",
                &spec.build_requires,
                &target_spec.build_requires,
            ),
        ] {
            let local_map = requirement_map(local_values);
            let target_map = requirement_map(target_values);
            let mut deps: BTreeSet<&str> = BTreeSet::new();
            deps.extend(local_map.keys().map(String::as_str));
            deps.extend(target_map.keys().map(String::as_str));
            for dep in deps {
                let local_here = local_map.get(dep);
                let target_there = target_map.get(dep);
                if local_here == target_there {
                    continue;
                }
                if entry_covers_requirement(&text, label, dep) {
                    continue;
                }
                let change = match (target_there, local_here) {
                    (None, Some(new)) => format!(
                        "adds {label}: {}",
                        new.iter().cloned().collect::<Vec<_>>().join(", ")
                    ),
                    (Some(old), None) => format!(
                        "drops {label}: {}",
                        old.iter().cloned().collect::<Vec<_>>().join(", ")
                    ),
                    (Some(old), Some(new)) => format!(
                        "changes {label} for {dep}: {} -> {}",
                        old.iter().cloned().collect::<Vec<_>>().join(", "),
                        new.iter().cloned().collect::<Vec<_>>().join(", ")
                    ),
                    (None, None) => continue,
                };
                flag(format!(
                    "spec {change} but no new entry mentions it — a spec-only change needs entry coverage"
                ));
            }
        }
        if spec.has_check != target_spec.has_check {
            let covered = text.contains("%check")
                || contains_word(&text, "check")
                || contains_word(&text, "test")
                || contains_word(&text, "tests")
                || text.contains("test suite");
            if !covered {
                let verb = if spec.has_check { "adds" } else { "drops" };
                flag(format!(
                    "spec {verb} a %check section but no new entry mentions it — a spec-only change needs entry coverage"
                ));
            }
        }
    }
    if let Some((name, line)) = baselibs_loc {
        let local_baselibs = local.files.contains_key("baselibs.conf");
        let target_baselibs = target.files.contains_key("baselibs.conf");
        if local_baselibs != target_baselibs {
            let text = baselibs_texts.join("\n");
            let covered =
                text.contains("baselibs") || text.contains("32-bit") || text.contains("32bit");
            if !covered {
                let verb = if local_baselibs { "adds" } else { "drops" };
                report.findings.push(Finding {
                    rule: Rule::SpecChangeCoverage,
                    file: name,
                    line,
                    upper_line: None,
                    message: format!(
                        "spec {verb} baselibs.conf but no new entry mentions it — a spec-only change needs entry coverage"
                    ),
                });
            }
        }
    }
    if !any_pair {
        report.skipped.push(Skipped {
            rule: Rule::SpecChangeCoverage,
            reason: "no .changes file with a spec in both snapshots — no spec diff to cover"
                .to_string(),
        });
    }
}

/// The dependency a `Requires:`/`BuildRequires:` value names: the
/// first token, or the package inside `pkgconfig(...)`.
fn requirement_name(value: &str) -> String {
    let first = value.split_whitespace().next().unwrap_or("");
    if let Some(inner) = first.strip_prefix("pkgconfig(") {
        if let Some(inner) = inner.strip_suffix(')') {
            return inner.to_string();
        }
    }
    first.to_string()
}

/// `Requires:`/`BuildRequires:` values grouped by the dependency
/// they name (lowercased), each with the values naming it.
fn requirement_map(values: &[String]) -> BTreeMap<String, BTreeSet<String>> {
    let mut map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for value in values {
        map.entry(requirement_name(value).to_lowercase())
            .or_default()
            .insert(value.clone());
    }
    map
}

/// Whether the new entries' text covers a requirement change: it
/// names the dependency, or names dependencies generically
/// (`Requires:` also accepts a `requires` word; `BuildRequires:`
/// a `buildrequires` word or a build-dependencies phrase).
fn entry_covers_requirement(text: &str, label: &str, dep: &str) -> bool {
    // A dependency name must appear as a whole word: a substring
    // match lets `mon` be covered by `Monday` and `utc` by any
    // word containing it.
    if contains_word(text, dep) {
        return true;
    }
    if label == "BuildRequires" {
        contains_word(text, "buildrequires")
            || text.contains("build dependenc")
            || text.contains("build-dependenc")
    } else {
        text.contains("dependenc") || contains_word(text, "requires")
    }
}

/// EntryClaimsMatchDiff — entry claims against the diff (target only): the new
/// entries' claims must match what the diff does. An update line
/// naming a version the spec does not carry, or a version bump
/// with no `Version:` change behind it, is a finding; so is a
/// patch the entry says is added or dropped when the file list
/// shows otherwise, or a patch the entry names that is in neither
/// the package directory nor the spec. The CVE direction — a CVE
/// the entry lists that the patch does not fix — is out of scope:
/// the snapshot carries patch files by name only, never content,
/// so no deterministic check can tell what a patch fixes. A pair
/// with no new entries is skipped silently: SubmissionCarriesEntry already reports
/// the missing entry.
fn check_entry_claims(
    local: &PackageSnapshot,
    parsed: &Parsed,
    target: &PackageSnapshot,
    target_parsed: &Parsed,
    report: &mut ValidationReport,
) {
    if target.files.is_empty() {
        report.skipped.push(Skipped {
            rule: Rule::EntryClaimsMatchDiff,
            reason: "target package does not exist (new package) — no diff to check claims against"
                .to_string(),
        });
        return;
    }
    let mut any_pair = false;
    for (name, file) in &parsed.changes {
        let Some(target_file) = target_parsed.changes.get(name) else {
            continue;
        };
        let stem = name.strip_suffix(".changes").unwrap_or(name);
        let spec_name = format!("{stem}.spec");
        let (Some(spec), Some(target_spec)) = (
            parsed.specs.get(&spec_name),
            target_parsed.specs.get(&spec_name),
        ) else {
            continue;
        };
        any_pair = true;
        if file.entries.len() <= target_file.entries.len() {
            continue;
        }
        let new_entries: Vec<&Entry> = file
            .entries
            .iter()
            .take(file.entries.len() - target_file.entries.len())
            .collect();
        for entry in &new_entries {
            check_version_claim(
                name,
                entry,
                spec.version.as_deref(),
                target_spec.version.as_deref(),
                report,
            );
            check_patch_claims(name, entry, local, target, spec, target_spec, report);
        }
    }
    if !any_pair {
        report.skipped.push(Skipped {
            rule: Rule::EntryClaimsMatchDiff,
            reason:
                "no .changes file with a spec in both snapshots — no diff to check claims against"
                    .to_string(),
        });
    }
}

/// The version an update line claims, when it names one: the first
/// token after the update prefix, normalised for comparison.
fn claimed_update_version(text: &str) -> Option<String> {
    let rest = update_line(text)?;
    let first = rest.split_whitespace().next()?;
    let claimed = claimed_version(first);
    if is_version_like(&claimed) {
        Some(claimed)
    } else {
        None
    }
}

/// A version token, normalised: a leading `v` stripped, trailing
/// punctuation stripped.
fn claimed_version(token: &str) -> String {
    let token = token.trim_matches(|c: char| matches!(c, ',' | '.' | ':' | ';' | ')' | ']'));
    token
        .strip_prefix('v')
        .or_else(|| token.strip_prefix('V'))
        .unwrap_or(token)
        .to_string()
}

/// Whether a token looks like a version: a digit, or `v` plus a
/// digit.
fn is_version_like(token: &str) -> bool {
    let token = token
        .strip_prefix('v')
        .or_else(|| token.strip_prefix('V'))
        .unwrap_or(token);
    token.chars().next().is_some_and(|c| c.is_ascii_digit())
}

/// EntryClaimsMatchDiff, version direction: the new entry's update line must name
/// the spec's `Version:`, and a version bump needs a `Version:`
/// change behind it. One finding per entry at most.
fn check_version_claim(
    changes_name: &str,
    entry: &Entry,
    local_version: Option<&str>,
    target_version: Option<&str>,
    report: &mut ValidationReport,
) {
    let Some(local_version) = local_version else {
        return;
    };
    let Some(target_version) = target_version else {
        return;
    };
    for (_, text, _) in entry.bullets() {
        let Some(claimed) = claimed_update_version(&text) else {
            continue;
        };
        // Versions compare by the script's ordering, like UpstreamReleases: a
        // leading `v` — or a trailing `.0` — is not a difference.
        if version_key(&claimed) != version_key(local_version) {
            report.findings.push(Finding {
                rule: Rule::EntryClaimsMatchDiff,
                file: changes_name.to_string(),
                line: entry.header_line,
                upper_line: None,
                message: format!(
                    "entry claims an update to {claimed} but the spec Version: is {local_version}"
                ),
            });
        } else if version_key(local_version) == version_key(target_version) {
            report.findings.push(Finding {
                rule: Rule::EntryClaimsMatchDiff,
                file: changes_name.to_string(),
                line: entry.header_line,
                upper_line: None,
                message: format!(
                    "entry claims an update to {claimed} but the spec Version: tag is unchanged vs the target ({local_version})"
                ),
            });
        }
        break;
    }
}

/// A patch filename token, stripped of surrounding punctuation
/// and a trailing sentence-final period — or `None` when the token
/// is not a patch file.
fn patch_token(token: &str) -> Option<&str> {
    let token = token
        .trim_matches(|c: char| !(c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | '+' | '/')));
    // A sentence-final period is not part of the filename: "Drop
    // fix-crash.patch." names fix-crash.patch, and the suffix test
    // below would otherwise fail silently.
    let token = token.strip_suffix('.').unwrap_or(token);
    if is_patch_file(token) {
        Some(token)
    } else {
        None
    }
}

/// The direction a bullet claims for a patch: the nearest add/drop
/// verb before the patch token in the same bullet, if any.
fn patch_claim_direction(words: &[&str], at: usize) -> Option<&'static str> {
    for word in words[..at].iter().rev() {
        let word = word
            .trim_matches(|c: char| !c.is_alphanumeric())
            .to_lowercase();
        match word.as_str() {
            "add" | "added" | "adds" | "adding" => return Some("added"),
            "drop" | "dropped" | "drops" | "dropping" | "remove" | "removed" | "removes"
            | "removing" | "delete" | "deleted" | "deletes" | "deleting" => {
                return Some("dropped");
            }
            _ => {}
        }
    }
    None
}

/// EntryClaimsMatchDiff, patch direction: a patch the entry says is added or
/// dropped must be added or dropped in the file list, and a patch
/// the entry names with no verb must exist in the package
/// directory or the spec. One finding per patch per entry.
fn check_patch_claims(
    changes_name: &str,
    entry: &Entry,
    local: &PackageSnapshot,
    target: &PackageSnapshot,
    spec: &SpecInfo,
    target_spec: &SpecInfo,
    report: &mut ValidationReport,
) {
    let mut flagged: BTreeSet<String> = BTreeSet::new();
    for (line_no, text, _) in entry.bullets() {
        let words: Vec<&str> = text.split_whitespace().collect();
        for (at, word) in words.iter().enumerate() {
            let Some(patch) = patch_token(word) else {
                continue;
            };
            if !flagged.insert(patch.to_string()) {
                continue;
            }
            let in_local = local.files.contains_key(patch);
            let in_target = target.files.contains_key(patch);
            match patch_claim_direction(&words, at) {
                Some("added") if !in_local => {
                    report.findings.push(Finding {
                        rule: Rule::EntryClaimsMatchDiff,
                        file: changes_name.to_string(),
                        line: line_no,
                        upper_line: None,
                        message: format!(
                            "entry says patch {patch} is added but the package carries no such file"
                        ),
                    });
                }
                Some("added") if in_target => {
                    report.findings.push(Finding {
                        rule: Rule::EntryClaimsMatchDiff,
                        file: changes_name.to_string(),
                        line: line_no,
                        upper_line: None,
                        message: format!(
                            "entry says patch {patch} is added but it is already in the target"
                        ),
                    });
                }
                Some("dropped") if in_local => {
                    report.findings.push(Finding {
                        rule: Rule::EntryClaimsMatchDiff,
                        file: changes_name.to_string(),
                        line: line_no,
                        upper_line: None,
                        message: format!(
                            "entry says patch {patch} is dropped but the package still carries it"
                        ),
                    });
                }
                Some("dropped") if !in_local && !in_target => {
                    report.findings.push(Finding {
                        rule: Rule::EntryClaimsMatchDiff,
                        file: changes_name.to_string(),
                        line: line_no,
                        upper_line: None,
                        message: format!(
                            "entry says patch {patch} is dropped but the package never carried it"
                        ),
                    });
                }
                None => {
                    let in_spec = spec
                        .patches
                        .iter()
                        .chain(target_spec.patches.iter())
                        .any(|value| value.rsplit('/').next().unwrap_or(value) == patch);
                    if !in_local && !in_target && !in_spec {
                        report.findings.push(Finding {
                            rule: Rule::EntryClaimsMatchDiff,
                            file: changes_name.to_string(),
                            line: line_no,
                            upper_line: None,
                            message: format!(
                                "entry names patch {patch}, which is in neither the package directory nor the spec"
                            ),
                        });
                    }
                }
                _ => {}
            }
        }
    }
}

/// A bullet that only names a mechanical file, dependency, or
/// license operation — it says nothing about what the new version
/// brings upstream, so it never counts as substantive detail for EntryNeedsDetail.
/// Mirrors the lines `generate` emits: patch add/drop (G2), source
/// add/drop (G4), dependency add/drop (G3), license change (G5).
/// A file add/drop is a single filename token (it carries an
/// extension); a multi-word addition is a real statement.
pub(crate) fn is_mechanical_bullet(text: &str) -> bool {
    let trimmed = text.trim_start();
    if let Some(rest) = trimmed
        .strip_prefix("- Add ")
        .or_else(|| trimmed.strip_prefix("- Drop "))
    {
        let rest = rest.trim();
        if !rest.contains(char::is_whitespace) && rest.contains('.') {
            return true;
        }
    }
    trimmed.starts_with("- Add Requires:")
        || trimmed.starts_with("- Drop Requires:")
        || trimmed.starts_with("- Add BuildRequires:")
        || trimmed.starts_with("- Drop BuildRequires:")
        || trimmed.starts_with("- Change License:")
}

/// A line carrying an unfilled generation slot, in one of the shapes
/// `generate` emits: a `reason: TODO` sub-bullet, or a `TODO: ...`
/// header. A bare word `TODO` quoted from upstream text is not a
/// slot — the shapes are what the generator writes.
fn is_unfilled_slot(line: &str) -> bool {
    line.contains("reason: TODO") || line.contains("TODO:")
}

/// ChangesFileFormat (file-global): the file ends with exactly one newline — the
/// skill's `--all` end-of-file checks, in the gate. A missing final
/// newline and trailing blank lines are findings; a trailing line
/// holding only whitespace counts as a blank line. An empty file is
/// already a ChangesFileFormat finding in `check_entry_format`, so it is skipped
/// here. `lines()` cannot see the ending, so this reads the raw
/// snapshot text (the load normalization keeps the trailing-newline
/// state, so the check sees what the file holds).
fn check_file_ending(
    changes_name: &str,
    file: &ChangesFile,
    text: &str,
    report: &mut ValidationReport,
) {
    if text.is_empty() {
        return;
    }
    if !text.ends_with('\n') {
        report.findings.push(Finding {
            rule: Rule::ChangesFileFormat,
            file: changes_name.to_string(),
            line: file.lines.len(),
            upper_line: None,
            message: "missing newline at end of file".to_string(),
        });
    } else if text.ends_with("\n\n")
        || text
            .lines()
            .last()
            .is_some_and(|line| !line.is_empty() && line.trim().is_empty())
    {
        report.findings.push(Finding {
            rule: Rule::ChangesFileFormat,
            file: changes_name.to_string(),
            line: file.lines.len(),
            upper_line: None,
            message: "trailing blank line(s) at end of file".to_string(),
        });
    }
}

/// EntryNeedsDetail: a version update carries more than a bare version line. The
/// author, not NEWS, decides there is nothing to say: a bare update
/// with no substantive line and no no-visible-changes statement is
/// a finding whether or not an upstream NEWS section exists for the
/// new version. NEWS only changes the message — when a section was
/// found, the finding names it as the material to distill.
/// A draft marker left by `generate` (`TODO` slots) is also a
/// needs-detail finding, update line or not: the human step has not
/// run yet.
fn check_bare_update(
    changes_name: &str,
    entry: &Entry,
    spec: Option<&SpecInfo>,
    target_spec: Option<&SpecInfo>,
    options: &ValidateOptions<'_>,
    report: &mut ValidationReport,
) {
    // A leftover generation slot is never a finished entry, update line or not.
    let has_todo_slot = entry
        .body_nonblank()
        .iter()
        .any(|(_, line)| is_unfilled_slot(line));
    if has_todo_slot {
        report.findings.push(Finding {
            rule: Rule::EntryNeedsDetail,
            file: changes_name.to_string(),
            line: entry.bullets().first().map(|(n, _, _)| *n).unwrap_or(entry.header_line),
            upper_line: None,
            message: "entry still carries unfilled generation slots (TODO) — fill in the reasons and the upstream highlights before filing"
                .to_string(),
        });
        return;
    }
    let bullets = entry.bullets();
    let update_lines: Vec<&(usize, String, usize)> = bullets
        .iter()
        .filter(|(_, text, _)| update_line(text).is_some())
        .collect();
    if update_lines.is_empty() {
        return;
    }
    // The version moved (target) or the entry is an update line at
    // all (local-only: the newest entry is presumed this SR's).
    let version_moved = match (spec, target_spec) {
        (Some(spec), Some(target)) => spec.version != target.version,
        _ => true,
    };
    if !version_moved {
        return;
    }
    // A URL-only bullet is not substantive detail either: a link
    // points at detail, it is not the detail — so an update line
    // plus only release-note links is still a bare update.
    let other: Vec<&(usize, String, usize)> = bullets
        .iter()
        .filter(|(_, text, _)| {
            update_line(text).is_none()
                && !is_mechanical_bullet(text)
                && !is_url_only_line(text)
                && !is_degenerate_bullet(text)
        })
        .collect();
    let states_no_change = entry.body_nonblank().iter().any(|(_, line)| {
        contains_ci(line, "no user-visible change")
            || contains_ci(line, "no user visible change")
            || contains_ci(line, "no visible change")
    });
    if other.is_empty() && !states_no_change {
        // NEWS only changes the message, never whether the rule
        // fires: with a section the author has material to distill,
        // without one the entry still needs its own summary. A
        // version-named update line keeps the version message; a
        // bare `Update ...` line without one gets the generic one.
        let names_version = update_lines.iter().any(|(_, text, _)| {
            update_line(text).is_some_and(|rest| {
                let first = rest.split_whitespace().next().unwrap_or("");
                let first = first
                    .strip_prefix('v')
                    .or_else(|| first.strip_prefix('V'))
                    .unwrap_or(first);
                first.chars().next().is_some_and(|c| c.is_ascii_digit())
            })
        });
        let message = if names_version {
            match options.news_section {
                Some(section) if !section.trim().is_empty() => {
                    "bare 'Update to <version>' with no summary of the upstream changes — upstream news exists for the new version; add substantive bullets, or state '* No user-visible changes'"
                }
                _ => {
                    "bare 'Update to <version>' with no summary of the changes — add substantive bullets, or state '* No user-visible changes'"
                }
            }
        } else {
            "bare update line with no summary of the changes — add substantive bullets, or state '* No user-visible changes'"
        };
        report.findings.push(Finding {
            rule: Rule::EntryNeedsDetail,
            file: changes_name.to_string(),
            line: entry
                .bullets()
                .first()
                .map(|(n, _, _)| *n)
                .unwrap_or(entry.header_line),
            upper_line: None,
            message: message.to_string(),
        });
    }
}

/// The update phrasing of a bullet line, if it is one: the text
/// after the update prefix. The prefix is one of `update to`,
/// `updated to`, `upgrade to`, `upgraded to`, `bump to`,
/// `bumped to`, or bare `update`, after an optional bullet marker
/// (`- `, `* `, `+ `, or a numbered `N. ` / `N) `). A bare
/// `Update 2.0` (no "to"), `Upgrade to 2.0`, `Bump to 2.0`, and an
/// unbulleted `Update to 2.0` line are update lines too —
/// `bullets()` already yields an unbulleted top-level line as a
/// bullet of its own, so the marker is optional here. The prefix
/// must be a word: `updates the docs` is not an update line, and
/// neither is `update the docs` — a bare `update` only names an
/// update when the next token looks like a version. The
/// longer prefixes run first, so `update to 2.0` reports the
/// remainder `2.0`, not `to 2.0`.
fn update_line(text: &str) -> Option<&str> {
    let mut rest = text.trim_start();
    rest = rest
        .strip_prefix("- ")
        .or_else(|| rest.strip_prefix("* "))
        .or_else(|| rest.strip_prefix("+ "))
        .unwrap_or(rest);
    rest = strip_numbered_marker(rest).unwrap_or(rest);
    let lower = rest.to_lowercase();
    for prefix in [
        "updated to",
        "update to",
        "upgraded to",
        "upgrade to",
        "bumped to",
        "bump to",
    ] {
        if let Some(after) = lower.strip_prefix(prefix) {
            if after.is_empty() || after.starts_with(' ') {
                return Some(rest[prefix.len()..].trim_start());
            }
        }
    }
    // A bare `update` only names an update when the next token
    // looks like a version (`Update 2.0`); `Update the docs` is a
    // plain bullet, not an update line.
    if let Some(after) = lower.strip_prefix("update") {
        if after.is_empty() || after.starts_with(' ') {
            let rest = rest["update".len()..].trim_start();
            let first = rest.split_whitespace().next().unwrap_or("");
            if is_version_like(first) {
                return Some(rest);
            }
        }
    }
    None
}

/// A bullet that carries no text: a bare marker (`- ` alone) or a
/// bare numbered marker (`1. ` alone). It is not substantive detail
/// for EntryNeedsDetail, and it does not stop a URL-only body from reading as
/// one — a body of URLs plus one empty bullet is still only URLs.
fn is_degenerate_bullet(text: &str) -> bool {
    // Only the leading whitespace goes: the trailing space of a
    // numbered marker (`1. `) is part of the marker, and trimming
    // it first would leave `1.` unstrippable.
    let rest = text.trim_start();
    let rest = rest
        .strip_prefix("- ")
        .or_else(|| rest.strip_prefix("* "))
        .or_else(|| rest.strip_prefix("+ "))
        .or_else(|| (rest.trim() == "-" || rest.trim() == "*" || rest.trim() == "+").then_some(""))
        .unwrap_or(rest);
    let rest = strip_numbered_marker(rest).unwrap_or(rest);
    rest.trim().is_empty()
}

/// EntryNeedsDetail: an entry whose body is only URLs carries no human-readable
/// summary — a link points at detail, it is not the detail. Blank
/// lines and bullet markers do not count as text: every non-blank
/// body line must hold nothing but URLs for the finding to fire, so
/// any human-readable line alongside the URLs passes. A leftover
/// generation slot fires its own EntryNeedsDetail finding instead — one finding
/// per entry.
fn check_url_only_body(changes_name: &str, entry: &Entry, report: &mut ValidationReport) {
    let lines = entry.body_nonblank();
    // A leftover generation slot already fires its own EntryNeedsDetail finding
    // in `check_bare_update`: one finding per entry, not two.
    if lines.iter().any(|(_, line)| is_unfilled_slot(line)) {
        return;
    }
    // A degenerate empty bullet carries no text: it neither counts
    // as human-readable nor as a URL, so a body of URLs plus one
    // empty bullet is still only URLs.
    let lines: Vec<(usize, &str)> = lines
        .into_iter()
        .filter(|(_, line)| !is_degenerate_bullet(line))
        .collect();
    if lines.is_empty() || !lines.iter().all(|(_, line)| is_url_only_line(line)) {
        return;
    }
    report.findings.push(Finding {
        rule: Rule::EntryNeedsDetail,
        file: changes_name.to_string(),
        line: lines.first().map(|(n, _)| *n).unwrap_or(entry.header_line),
        upper_line: None,
        message: "entry body is only URLs — add a human-readable summary of the changes; a link is not a summary"
            .to_string(),
    });
}

/// A body line that holds nothing but URLs: one or more `http://`
/// or `https://` links with no other text on the line. An optional
/// bullet marker — `-`, `*`, `+`, or a numbered `N. ` / `N) ` — is
/// stripped, as is one layer each of angle brackets and parentheses
/// around the links. Schemes are case-insensitive (RFC 3986); a
/// bare domain without a scheme is not a URL.
fn is_url_only_line(line: &str) -> bool {
    let mut rest = line.trim();
    rest = rest
        .strip_prefix("- ")
        .or_else(|| rest.strip_prefix("* "))
        .or_else(|| rest.strip_prefix("+ "))
        .unwrap_or(rest);
    rest = strip_numbered_marker(rest).unwrap_or(rest);
    rest = rest.trim();
    // One wrapper layer around the links, re-trimmed: `< https://…
    // >` holds spaces inside the brackets.
    if let Some(inner) = strip_one_wrapper(rest, '<', '>') {
        rest = inner;
    }
    if let Some(inner) = strip_one_wrapper(rest, '(', ')') {
        rest = inner;
    }
    !rest.is_empty() && rest.split_whitespace().all(is_url_token)
}

/// A numbered-list marker: leading digits plus `. ` or `) ` — or
/// a bare `.` / `)` at the end of the line. The load normalization
/// trims trailing whitespace, so an empty numbered bullet arrives
/// as `1.`, not `1. `, and the marker still has to strip.
fn strip_numbered_marker(line: &str) -> Option<&str> {
    let end = line.find(|c: char| !c.is_ascii_digit())?;
    if end == 0 {
        return None;
    }
    let rest = &line[end..];
    rest.strip_prefix(". ")
        .or_else(|| rest.strip_prefix(") "))
        .or_else(|| (rest == "." || rest == ")").then_some(""))
}

/// Strip one wrapper layer (`<…>` or `(…)`) when the inside holds
/// no further closer of the same kind — a genuinely wrapped group,
/// not two wrapped URLs side by side.
fn strip_one_wrapper(rest: &str, open: char, close: char) -> Option<&str> {
    let inner = rest.strip_prefix(open)?.strip_suffix(close)?;
    if inner.contains(close) {
        None
    } else {
        Some(inner.trim())
    }
}

/// One token that is nothing but a URL, with one layer each of angle
/// brackets and parentheses stripped. The scheme is matched
/// case-insensitively (RFC 3986) and must carry an address after
/// it — a bare `https://` is not a URL.
fn is_url_token(token: &str) -> bool {
    let mut token = token;
    if let Some(inner) = strip_one_wrapper(token, '<', '>') {
        token = inner;
    }
    if let Some(inner) = strip_one_wrapper(token, '(', ')') {
        token = inner;
    }
    let lower = token.to_ascii_lowercase();
    lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .is_some_and(|after| !after.is_empty())
}

/// LicenseMatchesSpec: a license named in the entry matches the spec `License:`
/// tag; a license change in the entry without a matching spec change
/// fails. License tokens are recognised two ways: a token in a line
/// that names a license (`Change LICENSE: GPLv3 -> SEGV-1.1`), or a
/// token that is itself a known license id. Normalisation maps the
/// common spellings to one form (`GPLv3` → `GPL-3.0`, `-only` /
/// `-or-later` stripped), so the comparison is on the license, not
/// the spelling.
fn check_license(
    changes_name: &str,
    entry: &Entry,
    spec: &SpecInfo,
    target_spec: Option<&SpecInfo>,
    report: &mut ValidationReport,
) {
    let Some(spec_license) = &spec.license else {
        return;
    };
    let spec_tokens = license_tokens_in_tag(spec_license);
    let mut flagged: BTreeSet<String> = BTreeSet::new();
    for (line_no, text) in entry.body_nonblank() {
        let mentions_license = contains_ci(text, "license") || contains_ci(text, "licence");
        for token in entry_tokens(text) {
            let Some(normalized) = normalize_license(&token) else {
                continue;
            };
            if !mentions_license && !is_known_license(&normalized) {
                continue;
            }
            if !spec_tokens.contains(&normalized) && !flagged.contains(&normalized) {
                flagged.insert(normalized.clone());
                report.findings.push(Finding {
                    rule: Rule::LicenseMatchesSpec,
                    file: changes_name.to_string(),
                    line: line_no,
                    upper_line: None,
                    message: format!(
                        "entry names license {normalized}, which the spec License: tag ({spec_license}) does not carry — a license change in the entry needs the matching spec change"
                    ),
                });
            }
        }
    }
    // The change directions, only when no token finding fired
    // above: the entry claims a license change while the spec
    // `License:` is unchanged vs the target — and the reverse, a
    // spec `License:` changed vs the target with an entry that
    // never mentions a license change.
    if flagged.is_empty() {
        if let Some(target_spec) = target_spec {
            if spec.license == target_spec.license {
                for (line_no, text) in entry.body_nonblank() {
                    let lower = text.to_lowercase();
                    // "change" as a word: "changes" claims a change,
                    // "exchange" and "unchanged" do not. A line that
                    // states there is no change is not a claim.
                    let claims_change = lower.contains("->")
                        || contains_word(&lower, "change")
                        || contains_word(&lower, "changes");
                    let negated = contains_word(&lower, "unchanged") || lower.contains("no change");
                    if (lower.contains("license") || lower.contains("licence"))
                        && claims_change
                        && !negated
                    {
                        report.findings.push(Finding {
                            rule: Rule::LicenseMatchesSpec,
                            file: changes_name.to_string(),
                            line: line_no,
                            upper_line: None,
                            message: "entry claims a license change but the spec License: tag is unchanged vs the target"
                                .to_string(),
                        });
                        break;
                    }
                }
            } else if !entry_mentions_license(entry) {
                let old = target_spec
                    .license
                    .as_deref()
                    .unwrap_or("(no License: tag)");
                let new = spec.license.as_deref().unwrap_or("(no License: tag)");
                report.findings.push(Finding {
                    rule: Rule::LicenseMatchesSpec,
                    file: changes_name.to_string(),
                    line: entry.header_line,
                    upper_line: None,
                    message: format!(
                        "spec License: tag changed vs the target ({old} -> {new}) but the entry does not mention a license change"
                    ),
                });
            }
        }
    }
}

/// Whether the entry mentions a license change at all: a line
/// containing `license` or `licence`, or a known license id.
fn entry_mentions_license(entry: &Entry) -> bool {
    entry.body_nonblank().iter().any(|(_, text)| {
        contains_ci(text, "license")
            || contains_ci(text, "licence")
            || entry_tokens(text)
                .iter()
                .any(|token| normalize_license(token).is_some_and(|n| is_known_license(&n)))
    })
}

/// Tokens of a text: runs of letters, digits, `+`, `-`, `.`.
fn entry_tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() || ch == '+' || ch == '-' || ch == '.' {
            current.push(ch);
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Normalise a license spelling to one form, or `None` when the
/// token does not look like a license id at all.
fn normalize_license(token: &str) -> Option<String> {
    let upper = token.to_uppercase();
    let base = upper
        .strip_suffix("-ONLY")
        .or_else(|| upper.strip_suffix("-OR-LATER"))
        .unwrap_or(&upper);
    let mapped = match base {
        "GPLV2" => "GPL-2.0",
        "GPLV3" => "GPL-3.0",
        "LGPLV2" => "LGPL-2.0",
        "LGPLV2.1" => "LGPL-2.1",
        "LGPLV3" => "LGPL-3.0",
        "AGPLV3" => "AGPL-3.0",
        "GPL-2" => "GPL-2.0",
        "GPL-3" => "GPL-3.0",
        "LGPL-2" => "LGPL-2.0",
        "LGPL-3" => "LGPL-3.0",
        "AGPL-1" => "AGPL-1.0",
        "AGPL-3" => "AGPL-3.0",
        other => other,
    };
    // A license id carries a letter and a digit, or is a known short
    // name. A bare version number ("2.0") is neither.
    let known_short = ["MIT", "ISC", "ZLIB", "BSD", "WTFPL", "UNLICENSE", "APACHE"];
    if (mapped.chars().any(|c| c.is_ascii_alphabetic())
        && mapped.chars().any(|c| c.is_ascii_digit()))
        || known_short.contains(&mapped)
    {
        Some(mapped.to_string())
    } else {
        None
    }
}

fn is_known_license(normalized: &str) -> bool {
    let known = [
        "GPL-2.0",
        "GPL-3.0",
        "LGPL-2.0",
        "LGPL-2.1",
        "LGPL-3.0",
        "AGPL-1.0",
        "AGPL-3.0",
        "MIT",
        "ISC",
        "ZLIB",
        "BSD",
        "BSD-2-CLAUSE",
        "BSD-3-CLAUSE",
        "APACHE-2.0",
        "MPL-2.0",
        "MPL-1.1",
        "ARTISTIC-2.0",
        "CC-BY-4.0",
        "CC0-1.0",
        "EPL-2.0",
        "EUPL-1.2",
        "OPENSSL",
        "PYTHON-2.0",
        "PHP-3.0",
        "PHP-3.01",
        "WTFPL",
        "UNLICENSE",
        "BSL-1.0",
        "CDDL-1.0",
    ];
    known.contains(&normalized)
}

/// The license ids a `License:` tag carries, normalised.
fn license_tokens_in_tag(tag: &str) -> BTreeSet<String> {
    tag.split(|c: char| c == '&' || c == '|' || c == '(' || c == ')' || c.is_whitespace())
        .filter(|token| {
            let upper = token.to_uppercase();
            upper != "AND" && upper != "OR" && upper != "WITH" && !token.is_empty()
        })
        .filter_map(normalize_license)
        .collect()
}

/// EntryAuthorMatchesSubmitter: the newest entry's author matches the resolved submitter
/// identity. The email identifies the submitter: when both the
/// entry author and the resolved identity carry an `<email>`, the
/// emails compare case-insensitively (a name spelled without
/// diacritics is the same submitter); otherwise the whole author
/// lines compare case-insensitively. An entry with no parsable
/// header has no author to compare — EntrySequence already flags it.
fn check_entry_author(
    changes_name: &str,
    entry: &Entry,
    expected_author: &str,
    report: &mut ValidationReport,
) {
    let Some(header) = &entry.header else {
        return;
    };
    if author_matches_identity(&header.author, expected_author) {
        return;
    }
    report.findings.push(Finding {
        rule: Rule::EntryAuthorMatchesSubmitter,
        file: changes_name.to_string(),
        line: entry.header_line,
        upper_line: None,
        message: format!(
            "entry author '{}' does not match the resolved submitter identity '{}' — file the entry under the submitter's identity",
            header.author, expected_author
        ),
    });
}

/// The `<email>` of an author line, when it carries one.
fn author_email(author: &str) -> Option<&str> {
    let start = author.find('<')?;
    let rest = &author[start + 1..];
    let end = rest.find('>')?;
    let email = &rest[..end];
    if email.is_empty() {
        None
    } else {
        Some(email)
    }
}

fn author_matches_identity(author: &str, expected: &str) -> bool {
    match (author_email(author), author_email(expected)) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => author.trim().eq_ignore_ascii_case(expected.trim()),
    }
}

/// BugReferences: bug references use the tracker abbreviations (`boo#`,
/// `bsc#`, `CVE-...`). Simplified port of `changes-lint.sh`: the
/// full script's not-affected attribution (which id a phrase names,
/// which sub-bullets a header lists) stays in the skill — this check
/// flags the shapes that need no attribution to decide.
fn check_bug_refs(changes_name: &str, entry: &Entry, report: &mut ValidationReport) {
    for (line_no, text) in entry.groups() {
        // `bnc#`: the old SUSE bugzilla abbreviation — use
        // `boo#`/`bsc#` instead.
        for id in bug_refs(&text, "bnc") {
            report.findings.push(Finding {
                rule: Rule::BugReferences,
                file: changes_name.to_string(),
                line: line_no,
                upper_line: None,
                message: format!(
                    "bug reference {id} uses the old bnc# abbreviation — use boo# (openSUSE) or bsc# (SUSE)"
                ),
            });
        }
        // Incomplete CVE ids: the bare-CVE arm below strips these first, so a partial id is not also a bare mention.
        let partials = partial_cve_ids(&text);
        for partial in &partials {
            report.findings.push(Finding {
                rule: Rule::BugReferences,
                file: changes_name.to_string(),
                line: line_no,
                upper_line: None,
                message: format!(
                    "incomplete CVE id ({partial}) — cite the full CVE-YYYY-NNNN, or leave it out"
                ),
            });
        }
        // A bare `CVE`/`CVEs` or a security claim with no full CVE id
        // in the group. A bug ref or GHSA stands in for a security
        // claim, never for bare `CVEs`; `CVE pending` claims nothing,
        // and neither does a negated claim (`no security fixes`).
        let has_full_cve = !full_cve_ids(&text).is_empty();
        let has_ref = !bug_refs(&text, "boo").is_empty()
            || !bug_refs(&text, "bsc").is_empty()
            || !bug_refs(&text, "bnc").is_empty()
            || text.to_uppercase().contains("GHSA-");
        let lower = text.to_lowercase();
        // A partial id reads as a bare `CVE` word to `contains_word`; strip the covered ids first.
        let mut stripped = lower.clone();
        for partial in &partials {
            stripped = stripped.replace(&partial.to_lowercase(), " ");
        }
        let bare_cve = contains_word(&stripped, "cve") || contains_word(&stripped, "cves");
        let security_claim = [
            "security fix",
            "security fixes",
            "security issue",
            "security issues",
            "security bug",
            "security bugs",
            "security problem",
            "security flaw",
            "security update",
            "security release",
            "vulnerability",
            "vulnerabilities",
        ]
        .iter()
        .any(|phrase| {
            let mut start = 0;
            while let Some(idx) = lower[start..].find(phrase) {
                let pos = start + idx;
                let before = &lower[..pos];
                let negated = before.ends_with("no ")
                    || before.ends_with("non-")
                    || before.ends_with("non ")
                    || before.ends_with("not a ")
                    || before.ends_with("without ");
                if !negated {
                    return true;
                }
                start = pos + phrase.len();
            }
            false
        });
        if bare_cve && !has_full_cve && !lower.contains("cve pending") {
            report.findings.push(Finding {
                rule: Rule::BugReferences,
                file: changes_name.to_string(),
                line: line_no,
                upper_line: None,
                message: "bullet says 'CVE'/'CVEs' without a full CVE id — cite each CVE-YYYY-NNNN, or describe the fix itself"
                    .to_string(),
            });
        } else if security_claim && !has_full_cve && !has_ref {
            report.findings.push(Finding {
                rule: Rule::BugReferences,
                file: changes_name.to_string(),
                line: line_no,
                upper_line: None,
                message: "bullet claims security fixes without a full CVE id — cite each CVE-YYYY-NNNN (with its boo#/bsc#), or describe the fix itself without the security claim"
                    .to_string(),
            });
        }
        // A CVE id named as not fixed, or cited for an issue the
        // entry says is not affected: every id in `.changes` reads
        // as fixed here, so the assessment belongs in the bug.
        let ids: Vec<String> = full_cve_ids(&text)
            .into_iter()
            .chain(bug_refs(&text, "boo"))
            .chain(bug_refs(&text, "bsc"))
            .chain(bug_refs(&text, "bnc"))
            .collect();
        if !ids.is_empty() {
            let not_fixed = NOT_FIXED.iter().any(|phrase| lower.contains(phrase));
            let not_affected = NOT_AFFECTED.iter().any(|phrase| lower.contains(phrase));
            // A fix statement is a fix verb that survives the
            // not-fixed / not-affected phrases being stripped: "is
            // not fixed yet" contains "fixed" as a substring, so a
            // plain substring search would read it as a fix. The
            // `- CVE-` carve-out (a fix laid out as a bare id line)
            // applies only when the group states no not-fixed /
            // not-affected phrase — `- CVE-… is not affected` is the
            // not-affected statement, not a fix.
            let plain = strip_phrases(&lower, &NOT_FIXED);
            let plain = strip_phrases(&plain, &NOT_AFFECTED);
            let states_a_fix = [
                "fix",
                "fixes",
                "fixed",
                "fixing",
                "address",
                "addresses",
                "addressed",
                "resolves",
                "resolved",
                "closes",
                "closed",
            ]
            .iter()
            .any(|verb| contains_word(&plain, verb))
                || ((text.starts_with("- CVE-") || text.starts_with("* CVE-"))
                    && !not_fixed
                    && !not_affected);
            if (not_fixed || not_affected) && !states_a_fix {
                report.findings.push(Finding {
                    rule: Rule::BugReferences,
                    file: changes_name.to_string(),
                    line: line_no,
                    upper_line: None,
                    message: format!(
                        "bullet cites {} for an issue it says is not fixed / not affected — the trackers read any CVE/boo#/bsc#/bnc# in .changes as fixed here; put the assessment in the bug comment",
                        ids.join(", ")
                    ),
                });
            }
        }
    }
}

/// Full `CVE-YYYY-NNNN` ids in a text (4+ digits in the second group).
fn full_cve_ids(text: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let upper = text.to_uppercase();
    let bytes = upper.as_bytes();
    let mut i = 0;
    while i + 4 <= bytes.len() {
        if upper[i..].starts_with("CVE-") {
            let after = &upper[i + 4..];
            let year: String = after.chars().take_while(char::is_ascii_digit).collect();
            if year.len() == 4 {
                let rest = &after[4..];
                if let Some(number) = rest.strip_prefix('-') {
                    let digits: String = number.chars().take_while(char::is_ascii_digit).collect();
                    if digits.len() >= 4 {
                        ids.push(format!("CVE-{year}-{digits}"));
                        i += 4 + 4 + 1 + digits.len();
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    ids
}

/// `CVE-` occurrences that are not full ids.
fn partial_cve_ids(text: &str) -> Vec<String> {
    let full = full_cve_ids(text);
    let mut partials = Vec::new();
    let upper = text.to_uppercase();
    let mut i = 0;
    while i + 4 <= upper.len() {
        if upper[i..].starts_with("CVE-") {
            let token: String = upper[i + 4..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == 'X' || *c == 'x')
                .collect();
            let id = format!("CVE-{token}");
            if !full.iter().any(|full| full == &id) && !partials.contains(&id) {
                partials.push(id);
            }
            i += 4 + token.len();
        } else {
            i += 1;
        }
    }
    partials
}

/// `boo#123456` style references for one tracker prefix.
fn bug_refs(text: &str, prefix: &str) -> Vec<String> {
    let lower = text.to_lowercase();
    let mut ids = Vec::new();
    let needle = format!("{prefix}#");
    let mut start = 0;
    while let Some(idx) = lower[start..].find(&needle) {
        let pos = start + idx;
        let after = &lower[pos + needle.len()..];
        let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
        if !digits.is_empty() {
            ids.push(format!("{prefix}#{digits}"));
        }
        start = pos + needle.len();
    }
    ids
}

/// Phrases that state an issue is not fixed here.
const NOT_FIXED: [&str; 17] = [
    "not fixed",
    "not yet fixed",
    "not addressed",
    "not yet addressed",
    "unfixed",
    "unpatched",
    "not patched",
    "still vulnerable",
    "still affected",
    "tracked separately",
    "does not fix",
    "did not fix",
    "do not fix",
    "doesn't fix",
    "remains open",
    "remains unfixed",
    "remains vulnerable",
];

/// Phrases that state an issue does not affect this package.
const NOT_AFFECTED: [&str; 11] = [
    "not affected",
    "does not affect",
    "doesn't affect",
    "is not affected by",
    "unaffected",
    "not vulnerable",
    "not impacted",
    "above the fixed version",
    "above the patched version",
    "already fixed upstream",
    "already fixed in",
];

/// A text with every occurrence of each phrase replaced by a space.
fn strip_phrases(text: &str, phrases: &[&str]) -> String {
    let mut out = text.to_string();
    for phrase in phrases {
        out = out.replace(phrase, " ");
    }
    out
}

/// A whole word in a lowercased text.
fn contains_word(lower: &str, word: &str) -> bool {
    let mut start = 0;
    while let Some(idx) = lower[start..].find(word) {
        let pos = start + idx;
        let before_ok = pos == 0 || !lower.as_bytes()[pos - 1].is_ascii_alphanumeric();
        let end = pos + word.len();
        let after_ok = end >= lower.len() || !lower.as_bytes()[end].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        start = pos + word.len();
    }
    false
}

/// One `.changes` file present in both snapshots with a spec pair:
/// the versions each side reads, when it can. The pairs
/// `check_release_coverage` ranges over, and the gate for the
/// upstream fetch — one pairing, so the gate and the check cannot
/// drift apart.
struct ReleasePair<'a> {
    name: &'a str,
    spec_name: String,
    file: &'a ChangesFile,
    target_file: &'a ChangesFile,
    old: Option<&'a str>,
    new: Option<&'a str>,
}

fn release_pairs<'a>(parsed: &'a Parsed, target_parsed: &'a Parsed) -> Vec<ReleasePair<'a>> {
    let mut out = Vec::new();
    for (name, file) in &parsed.changes {
        let Some(target_file) = target_parsed.changes.get(name) else {
            continue;
        };
        let stem = name.strip_suffix(".changes").unwrap_or(name);
        let spec_name = format!("{stem}.spec");
        let (Some(spec), Some(target_spec)) = (
            parsed.specs.get(&spec_name),
            target_parsed.specs.get(&spec_name),
        ) else {
            continue;
        };
        out.push(ReleasePair {
            name,
            spec_name,
            file,
            target_file,
            old: target_spec.version.as_deref(),
            new: spec.version.as_deref(),
        });
    }
    out
}

/// Whether any pair the UpstreamReleases check ranges over needs a release
/// list: readable versions, the checkout newer than the target's,
/// neither a snapshot, and the local `.changes` has at least one
/// entry. The gate for the upstream fetch — a same-version
/// validate, a downgrade, a snapshot validate, and a bump with an
/// empty `.changes` all resolve without a list (the check returns
/// OLDER, or the snapshot skip, or no entries, before touching
/// it), so none of them burns anonymous quota. The predicates are
/// the check's own, so gate and check cannot drift apart.
pub(crate) fn has_version_delta(local: &PackageSnapshot, target: &PackageSnapshot) -> bool {
    let parsed = parse_snapshot(local);
    let target_parsed = parse_snapshot(target);
    release_pairs(&parsed, &target_parsed).iter().any(|pair| {
        matches!((pair.old, pair.new), (Some(old), Some(new))
            if !old.contains('%')
                && !new.contains('%')
                && version_key(new) > version_key(old)
                && !is_snapshot(old)
                && !is_snapshot(new)
                && !pair.file.entries.is_empty())
    })
}

/// UpstreamReleases — upstream-release coverage. A port of the skill's
/// `changes-range.py`, in the deterministic half only: the versions
/// the range crosses must each be named in the new entries, a version
/// heading the new entries describe must not already be in the
/// target's `.changes`, and the checkout version must not be older
/// than the target's.
///
/// The script prints an undated release as `None`; here it prints
/// `release` instead.
fn check_release_coverage(
    parsed: &Parsed,
    target: &PackageSnapshot,
    target_parsed: &Parsed,
    releases: Option<&UpstreamReleases>,
    report: &mut ValidationReport,
) {
    if target.files.is_empty() {
        report.skipped.push(Skipped {
            rule: Rule::UpstreamReleases,
            reason: "target package does not exist (new package) — no range to check".to_string(),
        });
        return;
    }
    let mut any_pair = false;
    for pair in release_pairs(parsed, target_parsed) {
        let (old, new) = match (pair.old, pair.new) {
            (Some(old), Some(new)) if !old.contains('%') && !new.contains('%') => (old, new),
            (old, new) => {
                // An unreadable Version is a per-pair skip naming
                // it — the script raises UNKNOWN here — not a
                // silent `continue`, or a multi-spec check goes
                // partially silent. The target's Version is
                // reported first, as the script checks it first.
                let unreadable =
                    |v: Option<&str>| v.is_none() || v.is_some_and(|v| v.contains('%'));
                let (side, value) = if unreadable(old) {
                    ("the target", old)
                } else {
                    ("here", new)
                };
                let shown = match value {
                    Some(v) => format!("{v:?}"),
                    None => "None".to_string(),
                };
                report.skipped.push(Skipped {
                    rule: Rule::UpstreamReleases,
                    reason: format!(
                        "cannot read the Version of {} in {}: {}",
                        pair.spec_name, side, shown
                    ),
                });
                any_pair = true;
                continue;
            }
        };
        any_pair = true;
        check_release_range(
            pair.name,
            pair.file,
            pair.target_file,
            old,
            new,
            releases,
            report,
        );
    }
    if !any_pair {
        report.skipped.push(Skipped {
            rule: Rule::UpstreamReleases,
            reason: "no .changes file with a readable Version in both snapshots — no range \
                to check"
                .to_string(),
        });
    }
}

/// One `.changes` file's version range, in the script's order:
/// no change → new entries + `REPEATED` → `OLDER` (alone, dropping
/// `REPEATED` on that path) → `REPEATED` → snapshot skip → the
/// release-list handling → `MISSING`.
#[allow(clippy::too_many_arguments)]
fn check_release_range(
    name: &str,
    file: &ChangesFile,
    target_file: &ChangesFile,
    old: &str,
    new: &str,
    releases: Option<&UpstreamReleases>,
    report: &mut ValidationReport,
) {
    let old_key = version_key(old);
    let new_key = version_key(new);
    if old_key == new_key {
        return;
    }
    if new_key < old_key {
        // `OLDER`: the checkout version is older than the target's.
        // The one finding for the pair — the repeats drop on this
        // path, as the new entries describe the older version, not
        // a second copy of it — and it needs no entries at all, so
        // a separator-less `.changes` still reports it.
        report.findings.push(Finding {
            rule: Rule::UpstreamReleases,
            file: name.to_string(),
            line: file.entries.first().map(|e| e.header_line).unwrap_or(0),
            upper_line: None,
            message: format!(
                "{new} here is older than {old} in the target: a downgrade, or a checkout the \
                target has moved past"
            ),
        });
        return;
    }
    let target_headers: BTreeSet<&str> = target_file
        .entries
        .iter()
        .map(|e| e.header_raw.as_str())
        .collect();
    let mut fresh: Vec<&Entry> = Vec::new();
    for entry in &file.entries {
        if target_headers.contains(entry.header_raw.as_str()) {
            break;
        }
        fresh.push(entry);
    }
    let mut amended: Option<&str> = None;
    if fresh.is_empty() {
        if let Some(top) = file.entries.first() {
            fresh.push(top);
            amended = Some(top.header_raw.as_str());
        }
    }
    let Some(first) = fresh.first() else {
        return;
    };
    let line = first.header_line;
    // `REPEATED`: a version heading the new entries describe that
    // the target's `.changes` already does. The target headings
    // exclude the amended top entry, whose version moved — its
    // heading is the new one, not a repeat.
    let known: BTreeMap<VersionKey, String> = target_file
        .entries
        .iter()
        .filter(|e| Some(e.header_raw.as_str()) != amended)
        .flat_map(|e| heading_versions(&entry_text(e)))
        .collect();
    let mut repeated: Vec<(VersionKey, String)> = heading_versions(&entries_text(&fresh))
        .into_iter()
        .filter(|(key, _)| known.contains_key(key))
        .collect();
    repeated.sort();
    for (key, version) in repeated {
        let _ = key;
        report.findings.push(Finding {
            rule: Rule::UpstreamReleases,
            file: name.to_string(),
            line,
            upper_line: None,
            message: format!(
                "{version}: the new entries describe it, and the target's {name} already does"
            ),
        });
    }
    if is_snapshot(old) || is_snapshot(new) {
        report.skipped.push(Skipped {
            rule: Rule::UpstreamReleases,
            reason: "a snapshot version: no upstream release range to check".to_string(),
        });
        return;
    }
    let (fetched, tag_prefix) = match releases {
        None => {
            report.skipped.push(Skipped {
                rule: Rule::UpstreamReleases,
                reason: "no upstream release list supplied — the validate caller did not fetch one"
                    .to_string(),
            });
            return;
        }
        Some(UpstreamReleases::LookupFailed(reason)) => {
            report.skipped.push(Skipped {
                rule: Rule::UpstreamReleases,
                reason: reason.clone(),
            });
            return;
        }
        Some(UpstreamReleases::NoUpstream) => {
            report.skipped.push(Skipped {
                rule: Rule::UpstreamReleases,
                reason: "no upstream to ask: neither Source0, URL nor a _service obs_scm url \
                    names GitHub, GitLab, PyPI, npm or crates.io"
                    .to_string(),
            });
            return;
        }
        Some(UpstreamReleases::Fetched {
            releases,
            tag_prefix,
        }) => (releases, tag_prefix),
    };
    let crossed = match crossed_releases(fetched, tag_prefix.as_deref(), old, new) {
        Ok(crossed) => crossed,
        Err(reason) => {
            report.skipped.push(Skipped {
                rule: Rule::UpstreamReleases,
                reason,
            });
            return;
        }
    };
    // `MISSING`: a crossed release the new entries never name.
    let covered = named_versions(&entries_text(&fresh));
    for release in crossed {
        if covered.contains(&version_key(&release.version)) {
            continue;
        }
        let how = if !release.object {
            format!("tag {}, no release object", release.tag)
        } else if let Some(date) = &release.date {
            date.chars().take(10).collect()
        } else {
            "release".to_string()
        };
        report.findings.push(Finding {
            rule: Rule::UpstreamReleases,
            file: name.to_string(),
            line,
            upper_line: None,
            message: format!(
                "{} ({}): crossed, and the new entries never name it",
                release.version, how
            ),
        });
    }
}

/// The header line plus the body lines of one entry, as the script's
/// `entries()` chunks the file text.
fn entry_text(entry: &Entry) -> String {
    let mut text = entry.header_raw.clone();
    for (_, line) in &entry.body {
        text.push('\n');
        text.push_str(line);
    }
    text
}

fn entries_text(entries: &[&Entry]) -> String {
    entries
        .iter()
        .map(|e| entry_text(e))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The body lines of the new entries only — no header lines. The
/// header names the author and the date, whose words must never
/// satisfy coverage: a `Requires: utc` is not covered by `UTC` in
/// the header, and a `%check` addition is not covered by an author
/// named `Test User`.
fn entries_body_text(entries: &[&Entry]) -> String {
    entries
        .iter()
        .flat_map(|e| e.body.iter().map(|(_, line)| line.as_str()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A snapshot version: `+`/`~` plus a VCS marker and a date, as in
/// `1.2+git20240101` or `1.2~hg20240101`.
fn is_snapshot(version: &str) -> bool {
    let bytes = version.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if matches!(bytes[i], b'+' | b'~') {
            let rest = &version[i + 1..];
            let lower = rest.to_ascii_lowercase();
            for marker in ["git", "hg"] {
                if let Some(after) = lower.strip_prefix(marker) {
                    let after = after.strip_prefix('.').unwrap_or(after);
                    if after.len() >= 8 && after.as_bytes()[..8].iter().all(|b| b.is_ascii_digit())
                    {
                        return true;
                    }
                }
            }
        }
        i += 1;
    }
    false
}

/// The script's version ordering: the release numbers with trailing
/// zeros dropped, `0` for a pre-release and `1` otherwise, then the
/// numbers after the release for the tiebreak. It orders
/// `1.0 == 1.0.0 < 1.0.1-rc.1 < 1.0.1 < 1.1`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct VersionKey(Vec<u64>, u8, Vec<u64>);

fn version_key(version: &str) -> VersionKey {
    let stripped = version.trim_start_matches(|c: char| !c.is_ascii_digit());
    let bytes = stripped.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    while i + 1 < bytes.len() && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
    }
    let mut numbers: Vec<u64> = stripped[..i]
        .split('.')
        .map(|part| part.parse().unwrap_or(u64::MAX))
        .collect();
    while numbers.last() == Some(&0) {
        numbers.pop();
    }
    let rest = &stripped[i..];
    let pre = u8::from(!is_pre_release_rest(rest));
    let rest_numbers: Vec<u64> = rest
        .split(|c: char| !c.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .map(|part| part.parse().unwrap_or(u64::MAX))
        .collect();
    VersionKey(numbers, pre, rest_numbers)
}

/// The script's `PRE`, matched against the part after the release
/// numbers: a leading `-`/`~`, or a pre-release marker (optionally
/// after `.`/`_`) followed by digits and then the end or `.`/`+`.
fn is_pre_release_rest(rest: &str) -> bool {
    let bytes = rest.as_bytes();
    if bytes.first().is_some_and(|b| matches!(b, b'-' | b'~')) {
        return true;
    }
    let after_dot = if bytes.first().is_some_and(|b| matches!(b, b'.' | b'_')) {
        &rest[1..]
    } else {
        rest
    };
    // The script's PRE is `re.I`: `1.0.1.RC1` is a pre-release.
    let after_dot = after_dot.to_ascii_lowercase();
    let after_dot = after_dot.as_str();
    for marker in [
        "rc", "alpha", "beta", "pre", "preview", "dev", "a", "b", "c",
    ] {
        if let Some(after) = after_dot.strip_prefix(marker) {
            let digits = after.bytes().take_while(|b| b.is_ascii_digit()).count();
            let tail = &after[digits..];
            if tail.is_empty() || tail.starts_with(['.', '+']) {
                return true;
            }
        }
    }
    false
}

/// A word the script's `HEADING`/`LEAD` allows before the version
/// in a heading line.
fn is_heading_word(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "update"
            | "updates"
            | "updated"
            | "upgrade"
            | "upgraded"
            | "bump"
            | "bumped"
            | "to"
            | "the"
            | "new"
            | "upstream"
            | "version"
            | "versions"
            | "release"
            | "releases"
            | "change"
            | "changes"
            | "in"
            | "for"
            | "from"
            | "of"
            | "with"
            | "include"
            | "includes"
            | "including"
            | "also"
            | "and"
    )
}

/// The script's `HEADING`: a line that opens a version section —
/// the prefix plus a terminator (`:`, `(`, `,`, end of line,
/// ` - `, or ` \u2014 `).
fn heading_version(line: &str) -> Option<String> {
    let (version, rest) = heading_prefix_with_rest(line, true)?;
    let rest = rest.strip_prefix(']').unwrap_or(rest);
    let trimmed = rest.trim_start_matches([' ', '\t']);
    // The `-` / `—` alternatives demand a space before them: the
    // script's lookahead is `[ \t]-[ \t]`, not a bare dash, so
    // `1.2- foo` is no heading.
    let spaced = trimmed.len() < rest.len();
    let ok = trimmed.is_empty()
        || trimmed.starts_with(':')
        || trimmed.starts_with('(')
        || trimmed.starts_with(',')
        || (spaced && trimmed.starts_with('-') && trimmed[1..].starts_with([' ', '\t']))
        || (spaced
            && trimmed.starts_with('\u{2014}')
            && trimmed['\u{2014}'.len_utf8()..].starts_with([' ', '\t']));
    if ok {
        Some(version)
    } else {
        None
    }
}

/// The script's `LEAD`: a line that starts a version section — the
/// prefix with no terminator needed (a pasted NEWS heading such as
/// `  4.0.7 (released ...)`).
fn lead_version(line: &str) -> Option<String> {
    heading_prefix_with_rest(line, false).map(|(version, _)| version)
}

/// The version the heading prefix carries, with the text after
/// it for the terminator check. An indented line needs the bullet
/// for a heading; a lead also matches a bare indented version, as
/// in a pasted NEWS heading (`  4.0.7 (released ...)`).
fn heading_prefix_with_rest(line: &str, bullet_required: bool) -> Option<(String, &str)> {
    let mut rest = line;
    if rest.starts_with([' ', '\t']) {
        let trimmed = rest.trim_start_matches([' ', '\t']);
        if let Some(after) = trimmed.strip_prefix(['-', '*', '+']) {
            rest = after.trim_start_matches([' ', '\t']);
        } else if bullet_required {
            return None;
        } else {
            rest = trimmed;
        }
    } else if rest.starts_with(['-', '*', '+']) {
        rest = rest[1..].trim_start_matches([' ', '\t']);
    }
    if rest.starts_with('#') {
        rest = rest.trim_start_matches('#').trim_start_matches([' ', '\t']);
        if rest.is_empty() {
            return None;
        }
    }
    if let Some(after) = rest.strip_prefix('[') {
        rest = after;
    }
    let mut words = 0;
    while words < 6 {
        let token_end = rest.find([' ', '\t']).unwrap_or(rest.len());
        let token = &rest[..token_end];
        if !is_heading_word(token) {
            break;
        }
        words += 1;
        rest = rest[token_end..].trim_start_matches([' ', '\t']);
        if rest.is_empty() {
            return None;
        }
    }
    let rest = rest.strip_prefix(['v', 'V']).unwrap_or(rest);
    let bytes = rest.as_bytes();
    let mut j = 0;
    while j < bytes.len() && bytes[j].is_ascii_digit() {
        j += 1;
    }
    if j == 0 {
        return None;
    }
    let mut dots = 0;
    while j + 1 < bytes.len() && bytes[j] == b'.' && bytes[j + 1].is_ascii_digit() {
        dots += 1;
        j += 1;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
    }
    if dots == 0 {
        return None;
    }
    Some((rest[..j].to_string(), &rest[j..]))
}

/// All versions a text's heading lines carry, keyed by
/// [`version_key`]; a later heading for the same key wins, as in
/// the script's dict.
fn heading_versions(text: &str) -> BTreeMap<VersionKey, String> {
    let mut out = BTreeMap::new();
    for line in text.lines() {
        if let Some(version) = heading_version(line) {
            out.insert(version_key(&version), version);
        }
    }
    out
}

/// The script's `MENTION`: a bare version anywhere in a text, not
/// inside a longer number (`10.9.98` yields `10.9.98`, not `9.98`)
/// and not after a dash-digit (`1.2-3` yields nothing).
fn find_mentions(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let (start, digit_at) = if bytes[i].is_ascii_digit() {
            (i, i)
        } else if bytes[i] == b'v' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
            // Lowercase `v` only: the script's MENTION has no `re.I`,
            // so `V1.1` is never a mention.
            (i, i + 1)
        } else {
            i += 1;
            continue;
        };
        if start > 0 {
            let prev = bytes[start - 1];
            if prev.is_ascii_alphanumeric() || matches!(prev, b'.' | b'_' | b'-') {
                i += 1;
                continue;
            }
        }
        let mut j = digit_at;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        while j + 1 < bytes.len() && bytes[j] == b'.' && bytes[j + 1].is_ascii_digit() {
            j += 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
        }
        if j < bytes.len() {
            let next = bytes[j];
            if next.is_ascii_alphanumeric() || next == b'_' {
                i += 1;
                continue;
            }
            if next == b'.' && j + 1 < bytes.len() && bytes[j + 1].is_ascii_digit() {
                i += 1;
                continue;
            }
            if next == b'-' && j + 1 < bytes.len() && bytes[j + 1].is_ascii_digit() {
                i += 1;
                continue;
            }
        }
        out.push(text[digit_at..j].to_string());
        i = j;
    }
    out
}

/// The versions a text names, by the script's `named()`: a line
/// starts an item when it is a bullet or matches `LEAD` (or is the
/// first line); a non-blank line otherwise continues the last item;
/// a version is named when any item starting with `LEAD` mentions
/// it, anywhere in the joined item.
fn named_versions(text: &str) -> BTreeSet<VersionKey> {
    let mut items: Vec<String> = Vec::new();
    for line in text.lines() {
        let is_bullet = {
            let trimmed = line.trim_start_matches([' ', '\t']);
            trimmed.starts_with(['-', '*', '+']) && trimmed[1..].starts_with([' ', '\t'])
        };
        if is_bullet || lead_version(line).is_some() || items.is_empty() {
            items.push(line.to_string());
        } else if !line.trim().is_empty() {
            if let Some(last) = items.last_mut() {
                last.push('\n');
                last.push_str(line);
            }
        }
    }
    let mut out = BTreeSet::new();
    for item in items {
        if lead_version(item.lines().next().unwrap_or("")).is_some() {
            for mention in find_mentions(&item) {
                out.insert(version_key(&mention));
            }
        }
    }
    out
}

/// The releases strictly between the old and the new version, in
/// the script's `between()`: deduped by key (a release object wins
/// over a bare tag), the flagged track kept only when the old or
/// the new release is flagged itself, and releases dated after the
/// new one dropped. When the tag prefix is unknown, the list is
/// first filtered to the tag scheme of the tag carrying the new
/// version, per `in_scheme()`.
fn crossed_releases(
    releases: &[Release],
    tag_prefix: Option<&str>,
    old: &str,
    new: &str,
) -> Result<Vec<Release>, String> {
    let releases: Vec<Release> = match tag_prefix {
        Some(_) => releases.to_vec(),
        None => in_scheme(releases, new),
    };
    let mut by_key: BTreeMap<VersionKey, &Release> = BTreeMap::new();
    for release in &releases {
        let key = version_key(&release.version);
        if key.0.is_empty() {
            continue;
        }
        match by_key.get(&key) {
            Some(existing) if existing.object || !release.object => {}
            _ => {
                by_key.insert(key, release);
            }
        }
    }
    let lo = version_key(old);
    let hi = version_key(new);
    let Some(top) = by_key.get(&hi) else {
        return Err(format!(
            "{new} is not an upstream release there (a pre-release, a draft, or a tag outside \
            the Source0 tag scheme): no range to check"
        ));
    };
    let flagged_track = top.flagged || by_key.get(&lo).is_some_and(|r| r.flagged);
    let mut out = Vec::new();
    for (key, release) in &by_key {
        if !(lo < *key && *key < hi) {
            continue;
        }
        if release.flagged && !flagged_track {
            continue;
        }
        if let (Some(date), Some(top_date)) = (&release.date, &top.date) {
            if date > top_date {
                continue;
            }
        }
        out.push((*release).clone());
    }
    Ok(out)
}

/// The script's `in_scheme()`: when no tag prefix is known, keep
/// only the releases whose tag scheme matches the tag carrying the
/// new version — the shortest lead, preferring a release object.
/// The tag before its version, by length — the script's
/// `r["tag"][:len(tag) - len(version)]`, not a suffix check.
fn tag_lead<'a>(tag: &'a str, version: &str) -> &'a str {
    tag.get(..tag.len().saturating_sub(version.len()))
        .unwrap_or("")
}

fn in_scheme(releases: &[Release], new: &str) -> Vec<Release> {
    let new_key = version_key(new);
    let mut own: Vec<(bool, usize, String)> = releases
        .iter()
        .filter(|r| version_key(&r.version) == new_key)
        .map(|r| {
            let lead = tag_lead(&r.tag, &r.version).to_string();
            (!r.object, lead.len(), lead)
        })
        .collect();
    own.sort();
    let Some((_, _, lead)) = own.first() else {
        return releases.to_vec();
    };
    let lead = lead.clone();
    releases
        .iter()
        .filter(|r| tag_lead(&r.tag, &r.version) == lead.as_str())
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(files: &[(&str, &str)]) -> PackageSnapshot {
        PackageSnapshot {
            files: files
                .iter()
                .map(|(name, content)| ((*name).to_string(), (*content).to_string()))
                .collect(),
        }
    }

    fn header(day: &str) -> String {
        format!("{day} - Jane Packager <jane@example.com>")
    }

    fn changes_file(newest_body: &str, older: &str) -> String {
        let sep = "-".repeat(67);
        format!(
            "{sep}\n{}\n\n{}\n\n{sep}\n{}\n\n{}\n",
            header("Wed May 27 16:31:48 UTC 2026"),
            newest_body,
            header("Tue May 26 10:00:00 UTC 2026"),
            older
        )
    }

    /// A `.changes` file with one newer top entry than
    /// `changes_file`: the top entry is dated Jun 2, the two older
    /// entries are the ones `changes_file` writes.
    fn changes_file_with_newest(newest_body: &str) -> String {
        let sep = "-".repeat(67);
        format!(
            "{sep}\nTue Jun  2 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n{newest_body}\n\n{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 1.0\n\n{sep}\nTue May 26 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Initial package\n"
        )
    }

    const SPEC: &str = "Name:           foo\nVersion:        2.0\nLicense:        GPL-3.0-only\nSource0:        foo-2.0.tar.gz\nPatch0:         fix-crash.patch\n%changelog\n";

    const SPEC_NO_CHANGELOG: &str = "Name:           foo\nVersion:        2.0\nLicense:        GPL-3.0-only\nSource0:        foo-2.0.tar.gz\n";

    #[test]
    fn validate_flags_cet_old_headers_the_gate_scopes_away() {
        // The premise behind the gate's frozen-history rule: the
        // source validator flags a non-UTC old header wherever it
        // sits — it does not exit clean on pure-ftpd-shaped
        // content. The gate, not the validator, is what passes
        // pure-ftpd: it scopes EntrySequence to the entries the commit adds.
        let sep = "-".repeat(67);
        let changes = format!(
            "{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n\n{sep}\nTue Jun 17 07:57:50 UTC 2025 - Peter Simons <psimons@suse.com>\n\n- Initial package\n\n{sep}\nThu Nov 29 19:06:23 CET 2012 - sbrabec@suse.cz\n\n- Initial package\n\n{sep}\nFri Jun  5 13:38:32 CEST 2009 - coolo@novell.com\n\n- Initial package\n"
        );
        let local = snapshot(&[("foo.spec", SPEC), ("foo.changes", &changes)]);
        let report = validate(&local, None, &ValidateOptions::default());
        let entry_sequence: Vec<_> = report
            .findings
            .iter()
            .filter(|f| f.rule == Rule::EntrySequence)
            .collect();
        assert_eq!(entry_sequence.len(), 2, "findings: {:?}", report.findings);
        assert!(entry_sequence
            .iter()
            .all(|f| f.message.starts_with("header does not parse as ")));
        assert!(entry_sequence.iter().any(|f| f.line == 12));
        assert!(entry_sequence.iter().any(|f| f.line == 17));
    }

    #[test]
    fn clean_package_passes() {
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file(
                    "- Update to 2.0\n  * Fix a crash (boo#123456)",
                    "- Initial package",
                ),
            ),
            ("foo-2.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(report.passed(), "findings: {:?}", report.findings);
        // Local-only mode skips the target-relative rules, plus
        // EntryAuthorMatchesSubmitter (no identity passed).
        assert_eq!(report.skipped.len(), 8);
    }

    #[test]
    fn spec_has_changes_file_flags_a_spec_without_a_changes_file() {
        let local = snapshot(&[("foo.spec", SPEC)]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(report
            .findings
            .iter()
            .any(|f| f.rule == Rule::SpecHasChangesFile));
    }

    #[test]
    fn spec_has_changelog_and_version_tag_flag_a_bare_spec() {
        let local = snapshot(&[("foo.spec", "Name: foo\n"), ("foo.changes", "")]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(report
            .findings
            .iter()
            .any(|f| f.rule == Rule::SpecHasChangelog));
        assert!(report.findings.iter().any(|f| f.rule == Rule::VersionTag));
    }

    #[test]
    fn entry_sequence_flags_out_of_sequence_and_bad_dates() {
        let sep = "-".repeat(67);
        let text = format!(
            "{sep}\n{}\n\n- Update to 2.0\n\n{sep}\n{}\n\n- Initial package\n",
            header("Tue May 26 10:00:00 UTC 2026"),
            header("Wed May 27 16:31:48 UTC 2026"),
        );
        let local = snapshot(&[("foo.spec", SPEC), ("foo.changes", &text)]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(report
            .findings
            .iter()
            .any(|f| f.rule == Rule::EntrySequence));
    }

    #[test]
    fn entry_sequence_flags_the_duplicated_header_pair() {
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file(
                    "- Update to 2.0\n  * Wed May 27 2026 Jane Packager",
                    "- Initial package",
                ),
            ),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(report
            .findings
            .iter()
            .any(|f| f.rule == Rule::EntrySequence && f.message.contains("duplicated-header")));
    }

    #[test]
    fn entry_sequence_flags_a_meego_style_old_header() {
        // A canonical entry prepended over a
        // Meego-style old entry (separator, but a header with no
        // ` - ` separator and no time). The prepend succeeds, but
        // the local-only validate run flags the file: EntrySequence
        // fires on the old header line, and nothing else fires —
        // the new entry is clean. The strictness is correct: the
        // source validator reads the line after every separator
        // the same way, so tolerating the old header here would
        // only move the refusal to the Factory submission.
        let sep = "-".repeat(67);
        let text = format!(
            "{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n  * Fix a crash\n\n{sep}\nSat Apr 14 2007 Tobias Blomberg <t@example.com>\n\n- Initial package\n"
        );
        let local = snapshot(&[("foo.spec", SPEC), ("foo.changes", &text)]);
        let report = validate(&local, None, &ValidateOptions::default());
        let entry_sequence: Vec<_> = report
            .findings
            .iter()
            .filter(|f| f.rule == Rule::EntrySequence)
            .collect();
        assert_eq!(entry_sequence.len(), 1, "findings: {:?}", report.findings);
        assert_eq!(entry_sequence[0].file, "foo.changes");
        assert_eq!(entry_sequence[0].line, 8);
        assert!(entry_sequence[0]
            .message
            .contains("Sat Apr 14 2007 Tobias Blomberg"));
        // The refusal names the remedy: repair the header, do not
        // delete the entry.
        assert!(
            entry_sequence[0].message.contains("source validator")
                && entry_sequence[0].message.contains("repair this header"),
            "message: {}",
            entry_sequence[0].message
        );
        assert!(
            !report
                .findings
                .iter()
                .any(|f| f.rule == Rule::ChangesFileFormat),
            "findings: {:?}",
            report.findings
        );
        assert!(!report.passed());
    }

    #[test]
    fn repairing_a_meego_style_old_header_clears_entry_sequence() {
        // The svxlink remedy: the old header carries a time but no
        // ` - ` separator; adding the separator alone makes it
        // parse, and the whole file passes.
        let sep = "-".repeat(67);
        let text = format!(
            "{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n  * Fix a crash\n\n{sep}\nSat Apr 14 10:00:00 UTC 2007 - Tobias Blomberg <t@example.com>\n\n- Initial package\n"
        );
        let local = snapshot(&[("foo.spec", SPEC), ("foo.changes", &text)]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(report.passed(), "findings: {:?}", report.findings);
    }

    #[test]
    fn a_dateless_meego_header_needs_a_time_as_well() {
        // The dateless Meego header cannot be repaired by the
        // separator alone: with ` - ` added but no time it still
        // does not parse, so EntrySequence still fires. Supplying midnight UTC
        // with the separator clears it.
        let sep = "-".repeat(67);
        let unrepaired = format!(
            "{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n  * Fix a crash\n\n{sep}\nSat Apr 14 2007 - Tobias Blomberg <t@example.com>\n\n- Initial package\n"
        );
        let local = snapshot(&[("foo.spec", SPEC), ("foo.changes", &unrepaired)]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule == Rule::EntrySequence),
            "findings: {:?}",
            report.findings
        );
        let repaired = unrepaired.replace(
            "Sat Apr 14 2007 - Tobias Blomberg",
            "Sat Apr 14 00:00:00 UTC 2007 - Tobias Blomberg",
        );
        let local = snapshot(&[("foo.spec", SPEC), ("foo.changes", &repaired)]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(report.passed(), "findings: {:?}", report.findings);
    }

    #[test]
    fn separator_less_meego_history_is_refused_by_changes_file_format_not_entry_sequence() {
        // The pure Meego shape prepended over: the parser sees a
        // single entry (the new one) whose body is the whole old
        // file, so no old header exists for EntrySequence to fire on — but ChangesFileFormat
        // lints the newest entry's body, and the old
        // `* Day Mon DD YYYY Name` lines are top-level `*` bullets
        // with no `-` above them. The gate still refuses; the remedy
        // is converting the old history to separated entries.
        let sep = "-".repeat(67);
        let old = "* Sat Apr 14 2007 Tobias Blomberg <t@example.com>\n- Old Meego change\n\n* Fri Apr 13 2007 Tobias Blomberg <t@example.com>\n- Older change\n";
        let text = format!(
            "{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n\n{old}"
        );
        let local = snapshot(&[("foo.spec", SPEC), ("foo.changes", &text)]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(
            !report
                .findings
                .iter()
                .any(|f| f.rule == Rule::EntrySequence),
            "findings: {:?}",
            report.findings
        );
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule == Rule::ChangesFileFormat
                    && f.message.contains("'*' bullet at the top level")),
            "findings: {:?}",
            report.findings
        );
        assert!(!report.passed());
    }

    #[test]
    fn changes_file_belongs_to_package_flags_a_changes_file_for_no_subpackage() {
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file("- Update to 2.0", "- Initial package"),
            ),
            (
                "foo-doc.changes",
                &changes_file("- Update to 2.0", "- Initial package"),
            ),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(report
            .findings
            .iter()
            .any(|f| f.rule == Rule::ChangesFileBelongsToPackage && f.file == "foo-doc.changes"));
    }

    #[test]
    fn files_referenced_in_spec_flags_an_unreferenced_file() {
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file("- Update to 2.0", "- Initial package"),
            ),
            ("foo-2.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
            ("stray.txt", "nothing references me"),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(report
            .findings
            .iter()
            .any(|f| f.rule == Rule::FilesReferencedInSpec && f.file == "stray.txt"));
    }

    #[test]
    fn changes_file_format_flags_format_defects_in_the_newest_entry() {
        let sep = "-".repeat(67);
        // 66 dashes, no blank line after the header, a 70-char line,
        // a `+` bullet, and a bare prose line.
        let bad_sep = "-".repeat(66);
        let text = format!(
            "{bad_sep}\n{}\n- Update to 2.0, a very long line that runs past sixty-seven characters for sure\n  + third level\nbare prose\n\n{sep}\n{}\n\n- Initial package\n",
            header("Wed May 27 16:31:48 UTC 2026"),
            header("Tue May 26 10:00:00 UTC 2026"),
        );
        let local = snapshot(&[("foo.spec", SPEC), ("foo.changes", &text)]);
        let report = validate(&local, None, &ValidateOptions::default());
        let changes_file_format: Vec<&Finding> = report
            .findings
            .iter()
            .filter(|f| f.rule == Rule::ChangesFileFormat)
            .collect();
        assert!(changes_file_format
            .iter()
            .any(|f| f.message.contains("66 dashes")));
        assert!(changes_file_format
            .iter()
            .any(|f| f.message.contains("blank line after")));
        assert!(changes_file_format.iter().any(|f| f.message.contains("67")));
        assert!(changes_file_format
            .iter()
            .any(|f| f.message.contains("third-level")));
        assert!(changes_file_format
            .iter()
            .any(|f| f.message.contains("neither bullet")));
    }

    #[test]
    fn changes_file_format_flags_a_request_number_in_the_entry() {
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file(
                    "- Update to 2.0 (lands after sr#1385697)",
                    "- Initial package",
                ),
            ),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(report
            .findings
            .iter()
            .any(|f| f.rule == Rule::ChangesFileFormat && f.message.contains("submit request")));
    }

    #[test]
    fn entry_needs_detail_flags_a_bare_update_when_news_exists() {
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file("- Update to 2.0", "- Initial package"),
            ),
        ]);
        let options = ValidateOptions {
            entries: 1,
            news_section: Some("## 2.0\n\n- Fix a crash\n"),
            ..Default::default()
        };
        let report = validate(&local, None, &options);
        assert!(report
            .findings
            .iter()
            .any(|f| f.rule == Rule::EntryNeedsDetail && f.message.contains("bare 'Update")));
    }

    #[test]
    fn entry_needs_detail_flags_a_bare_update_when_no_news_exists() {
        // No NEWS section: the author, not NEWS, decides there is
        // nothing to say — the bare update is still a finding, with
        // a message that does not claim upstream news exists.
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file("- Update to 2.0", "- Initial package"),
            ),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(report
            .findings
            .iter()
            .any(|f| f.rule == Rule::EntryNeedsDetail
                && f.message.contains("bare 'Update")
                && !f.message.contains("upstream news exists")));
        assert!(!report
            .skipped
            .iter()
            .any(|s| s.rule == Rule::EntryNeedsDetail));
    }

    #[test]
    #[allow(deprecated)]
    fn deprecated_option_fields_are_ignored() {
        // The 0.2.2 fields keep compiling for existing struct
        // literals; they change nothing — EntryNeedsDetail reads `news_section`
        // alone, so the same input yields the same report whether
        // the fields are set or not.
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file("- Update to 2.0", "- Initial package"),
            ),
        ]);
        let baseline = validate(&local, None, &ValidateOptions::default());
        let with_fields = validate(
            &local,
            None,
            &ValidateOptions {
                entries: 1,
                news_section: None,
                releases: None,
                expected_author: None,
                tarball_present: true,
                news_lookup_failed: true,
            },
        );
        for report in [baseline, with_fields] {
            assert!(report
                .findings
                .iter()
                .any(|f| f.rule == Rule::EntryNeedsDetail && f.message.contains("bare 'Update")));
            assert!(!report
                .skipped
                .iter()
                .any(|s| s.rule == Rule::EntryNeedsDetail));
        }
    }

    #[test]
    fn entry_needs_detail_passes_when_the_entry_states_no_visible_changes() {
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file(
                    "- Update to 2.0\n  * No user-visible changes",
                    "- Initial package",
                ),
            ),
        ]);
        let options = ValidateOptions {
            entries: 1,
            news_section: Some("## 2.0\n\n- Fix a crash\n"),
            ..Default::default()
        };
        let report = validate(&local, None, &options);
        assert!(!report
            .findings
            .iter()
            .any(|f| f.rule == Rule::EntryNeedsDetail));
    }

    #[test]
    fn license_matches_spec_flags_a_license_the_spec_does_not_carry() {
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file(
                    "- Update to 2.0\n  * Change LICENSE: GPLv3 -> SEGV-1.1",
                    "- Initial package",
                ),
            ),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(report
            .findings
            .iter()
            .any(|f| f.rule == Rule::LicenseMatchesSpec && f.message.contains("SEGV-1.1")));
        // GPLv3 normalises to GPL-3.0, which the spec carries.
        assert!(!report
            .findings
            .iter()
            .any(|f| f.rule == Rule::LicenseMatchesSpec && f.message.contains("GPL-3.0,")));
    }

    #[test]
    fn bug_references_flags_bnc_incomplete_cve_and_bare_cve_claims() {
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file(
                    "- Update to 2.0\n  * Fix a crash (bnc#123456)\n  * Security fixes, see CVE-2026\n  * Fixes CVEs",
                    "- Initial package",
                ),
            ),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        let bug_references: Vec<&Finding> = report
            .findings
            .iter()
            .filter(|f| f.rule == Rule::BugReferences)
            .collect();
        assert!(bug_references.iter().any(|f| f.message.contains("bnc#")));
        assert!(bug_references
            .iter()
            .any(|f| f.message.contains("incomplete CVE")));
        assert!(bug_references
            .iter()
            .any(|f| f.message.contains("without a full CVE id")));
    }

    #[test]
    fn bug_references_reports_one_incomplete_cve_id_once() {
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file("- Update to 2.0\n- Fix CVE-2026-12", "- Initial package"),
            ),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        let bug_references: Vec<&Finding> = report
            .findings
            .iter()
            .filter(|f| f.rule == Rule::BugReferences)
            .collect();
        assert_eq!(bug_references.len(), 1, "findings: {:?}", report.findings);
        assert!(bug_references[0].message.contains("incomplete CVE"));
    }

    #[test]
    fn bug_references_flags_a_cve_named_as_not_fixed() {
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file(
                    "- Update to 2.0\n  * CVE-2026-12345 is not fixed yet, tracked separately",
                    "- Initial package",
                ),
            ),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(report.findings.iter().any(
            |f| f.rule == Rule::BugReferences && f.message.contains("not fixed / not affected")
        ));
    }

    #[test]
    fn target_rules_submission_carries_entry_patches_mentioned_in_changelog_entry_sequence() {
        let target_spec = SPEC.replace("Version:        2.0", "Version:        1.0");
        let target = snapshot(&[
            ("foo.spec", &target_spec),
            (
                "foo.changes",
                &changes_file("- Update to 1.0", "- Initial package"),
            ),
            ("foo-1.0.tar.gz", "binary"),
            ("old.patch", "diff"),
        ]);
        // Local: version bump, old patch dropped, new patch added but
        // not mentioned; .changes identical to the target.
        let local_spec = SPEC.replace(
            "Patch0:         fix-crash.patch",
            "Patch0:         new.patch",
        );
        let local = snapshot(&[
            ("foo.spec", &local_spec),
            (
                "foo.changes",
                &changes_file("- Update to 1.0", "- Initial package"),
            ),
            ("foo-2.0.tar.gz", "binary"),
            ("new.patch", "diff"),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        // SubmissionCarriesEntry: no .changes differs. PatchesMentionedInChangelog: old.patch dropped and
        // new.patch added, neither named.
        assert!(report
            .findings
            .iter()
            .any(|f| f.rule == Rule::SubmissionCarriesEntry));
        let patches_mentioned: Vec<&Finding> = report
            .findings
            .iter()
            .filter(|f| f.rule == Rule::PatchesMentionedInChangelog)
            .collect();
        assert_eq!(patches_mentioned.len(), 2);
        // EntrySequence target-relative: the newest local entry is not newer
        // than the target's (same timestamp).
        assert!(report
            .findings
            .iter()
            .any(|f| f.rule == Rule::EntrySequence));
    }

    #[test]
    fn target_rules_patches_mentioned_in_changelog_passes_when_patches_are_named() {
        let target_spec = SPEC.replace("Version:        2.0", "Version:        1.0");
        let target = snapshot(&[
            ("foo.spec", &target_spec),
            (
                "foo.changes",
                &changes_file("- Update to 1.0", "- Initial package"),
            ),
            ("foo-1.0.tar.gz", "binary"),
            ("old.patch", "diff"),
        ]);
        let local_spec = SPEC.replace(
            "Patch0:         fix-crash.patch",
            "Patch0:         new.patch",
        );
        let local = snapshot(&[
            ("foo.spec", &local_spec),
            (
                "foo.changes",
                &changes_file(
                    "- Update to 2.0\n  * Drop old.patch, add new.patch",
                    "- Initial package",
                ),
            ),
            ("foo-2.0.tar.gz", "binary"),
            ("new.patch", "diff"),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(!report
            .findings
            .iter()
            .any(|f| f.rule == Rule::PatchesMentionedInChangelog));
        assert!(!report
            .findings
            .iter()
            .any(|f| f.rule == Rule::SubmissionCarriesEntry));
    }

    #[test]
    fn target_rules_old_entries_must_match_after_normalization() {
        let target = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file("- Update to 1.0", "- Initial package"),
            ),
        ]);
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file("- Update to 2.0", "- Initial package (edited)"),
            ),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(report.findings.iter().any(
            |f| f.rule == Rule::ChangesFileFormat && f.message.contains("older entry differs")
        ));
    }

    #[test]
    fn target_rules_old_entries_match_when_only_normalization_differs() {
        // The older entry differs only by trailing whitespace —
        // exactly what `generate --write` strips — so ChangesFileFormat stays
        // silent. (CRLF never reaches the comparison: `lines()`
        // strips it at parse time.) The local file carries one
        // genuinely new entry on top, so the comparison runs over
        // the two older entries, headers included.
        let target = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file("- Update to 1.0", "- Initial package"),
            ),
        ]);
        let sep = "-".repeat(67);
        let local_changes = format!(
            "{sep}\nThu May 28 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n\n{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 1.0\n\n{sep}\nTue May 26 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Initial package   \n"
        );
        let local = snapshot(&[("foo.spec", SPEC), ("foo.changes", &local_changes)]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(!report.findings.iter().any(
            |f| f.rule == Rule::ChangesFileFormat && f.message.contains("older entry differs")
        ));
    }

    #[test]
    fn target_rules_old_entries_match_when_only_the_trailing_blank_line_is_trimmed() {
        // The target's .changes ends in a blank line, the form the
        // previous client wrote. Trimming that blank line — exactly
        // what `generate --write` does — is the sanctioned repair,
        // not an altered entry: ChangesFileFormat stays silent over the older
        // entries, and the file-ending check passes on the trimmed
        // file.
        let target = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &format!("{}\n", changes_file("- Update to 1.0", "- Initial package")),
            ),
        ]);
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file_with_newest("- Update to 2.0\n  * Fix a crash (boo#123456)"),
            ),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(!report.findings.iter().any(
            |f| f.rule == Rule::ChangesFileFormat && f.message.contains("older entry differs")
        ));
        assert!(!report.findings.iter().any(
            |f| f.rule == Rule::ChangesFileFormat && f.message.contains("trailing blank line")
        ));
    }

    #[test]
    fn target_rules_trailing_blank_line_still_flags_when_the_target_ends_the_same_way() {
        // Keeping the target's trailing blank line does not hide
        // the file-ending finding: the file as submitted still ends
        // in a blank line, and the trim is the repair. The older
        // entries themselves match — only the ending fires.
        let target = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &format!("{}\n", changes_file("- Update to 1.0", "- Initial package")),
            ),
        ]);
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &format!(
                    "{}\n",
                    changes_file_with_newest("- Update to 2.0\n  * Fix a crash (boo#123456)")
                ),
            ),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(report.findings.iter().any(
            |f| f.rule == Rule::ChangesFileFormat && f.message.contains("trailing blank line")
        ));
        assert!(!report.findings.iter().any(
            |f| f.rule == Rule::ChangesFileFormat && f.message.contains("older entry differs")
        ));
    }

    #[test]
    fn target_rules_old_entries_still_differ_when_the_last_entry_is_edited() {
        // Trimming the blank line forgives only the blank line: an
        // edited bullet in the last entry still flags, even on a
        // file whose trailing blank line was trimmed.
        let target = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &format!("{}\n", changes_file("- Update to 1.0", "- Initial package")),
            ),
        ]);
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file_with_newest("- Update to 2.0\n  * Fix a crash (boo#123456)")
                    .replace("- Initial package", "- Initial package (edited)"),
            ),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(report.findings.iter().any(
            |f| f.rule == Rule::ChangesFileFormat && f.message.contains("older entry differs")
        ));
    }

    #[test]
    fn target_rules_old_entries_match_when_the_target_ends_in_a_whitespace_only_line() {
        // A trailing whitespace-only line is a blank line once the
        // whole-file normalization trims each line, so it forgives
        // like a trailing blank line: ChangesFileFormat stays silent over the
        // older entries, and the local file ends clean.
        let target = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &format!(
                    "{}   \n",
                    changes_file("- Update to 1.0", "- Initial package")
                ),
            ),
        ]);
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file_with_newest("- Update to 2.0\n  * Fix a crash (boo#123456)"),
            ),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(!report.findings.iter().any(
            |f| f.rule == Rule::ChangesFileFormat && f.message.contains("older entry differs")
        ));
        assert!(!report.findings.iter().any(
            |f| f.rule == Rule::ChangesFileFormat && f.message.contains("trailing blank line")
        ));
    }

    #[test]
    fn target_rules_old_entries_match_when_the_local_ends_in_a_whitespace_only_line() {
        // Symmetric: the local file's trailing whitespace-only line
        // is the same blank line after normalization, so the older
        // entries match — while the file-ending check still fires on
        // the submitted file.
        let target = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file("- Update to 1.0", "- Initial package"),
            ),
        ]);
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &format!(
                    "{}   \n",
                    changes_file_with_newest("- Update to 2.0\n  * Fix a crash (boo#123456)")
                ),
            ),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(!report.findings.iter().any(
            |f| f.rule == Rule::ChangesFileFormat && f.message.contains("older entry differs")
        ));
        assert!(report.findings.iter().any(
            |f| f.rule == Rule::ChangesFileFormat && f.message.contains("trailing blank line")
        ));
    }

    #[test]
    fn target_rules_old_entries_match_across_legacy_encodings() {
        // PROBE3: the local older entry is Latin-1 (`- Fix the
        // thé` with a 0xE9 byte) and the target's is UTF-8. The
        // local snapshot is normalized at load, so the two read as
        // the same entry and ChangesFileFormat stays silent — a lossy re-decode
        // (U+FFFD) would have flagged it.
        let target = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file("- Update to 1.0", "- Fix the thé"),
            ),
        ]);
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("foo.spec"), SPEC).unwrap();
        let sep = "-".repeat(67);
        let local_changes = format!(
            "{sep}\nThu May 28 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n\n{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 1.0\n\n{sep}\nTue May 26 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Fix the thé\n"
        );
        // The older entry's `thé` is Latin-1: its UTF-8 bytes
        // C3 A9 become the single byte E9.
        let mut local_bytes = local_changes.into_bytes();
        let needle = "thé".as_bytes();
        let pos = local_bytes
            .windows(needle.len())
            .position(|window| window == needle)
            .expect("the older entry carries thé");
        local_bytes.splice(pos + 2..pos + 4, [0xE9]);
        std::fs::write(dir.path().join("foo.changes"), &local_bytes).unwrap();
        let local = PackageSnapshot::from_dir(dir.path()).unwrap();
        assert!(local.files["foo.changes"].contains("Fix the thé"));
        assert!(!local.files["foo.changes"].contains('\u{FFFD}'));
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(!report.findings.iter().any(
            |f| f.rule == Rule::ChangesFileFormat && f.message.contains("older entry differs")
        ));
    }

    #[test]
    fn new_package_skips_the_diff_rules() {
        let target = PackageSnapshot::default();
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file("- Update to 2.0", "- Initial package"),
            ),
            ("foo-2.0.tar.gz", "binary"),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(report
            .skipped
            .iter()
            .any(|s| s.rule == Rule::PatchesMentionedInChangelog));
        assert!(!report
            .findings
            .iter()
            .any(|f| f.rule == Rule::PatchesMentionedInChangelog));
    }

    #[test]
    fn diff_added_removed_finds_both_sides() {
        let old: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
        let new: Vec<String> = ["a", "x", "c", "d"].iter().map(|s| s.to_string()).collect();
        let (added, removed) = diff_added_removed(&old, &new);
        assert_eq!(added, ["x", "d"]);
        assert_eq!(removed, ["b"]);
    }

    #[test]
    fn license_normalisation_maps_spellings() {
        assert_eq!(normalize_license("GPLv3").as_deref(), Some("GPL-3.0"));
        assert_eq!(
            normalize_license("GPL-3.0-only").as_deref(),
            Some("GPL-3.0")
        );
        assert_eq!(normalize_license("MIT").as_deref(), Some("MIT"));
        assert_eq!(normalize_license("SEGV-1.1").as_deref(), Some("SEGV-1.1"));
        assert_eq!(normalize_license("change"), None);
        let tags = license_tokens_in_tag("GPL-3.0-only AND LGPL-2.1-or-later");
        assert!(tags.contains("GPL-3.0"));
        assert!(tags.contains("LGPL-2.1"));
    }

    #[test]
    fn entry_needs_detail_flags_a_bare_update_with_only_a_tarball_line() {
        // A version line plus a tarball rename is still a bare
        // entry: the file-list line says nothing about what the new
        // version brings.
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file("- Update to 2.0\n- Add foo-2.0.tar.gz", "- Initial package"),
            ),
        ]);
        let options = ValidateOptions {
            entries: 1,
            news_section: Some("## 2.0\n\n- Fix a crash\n"),
            ..Default::default()
        };
        let report = validate(&local, None, &options);
        assert!(report
            .findings
            .iter()
            .any(|f| f.rule == Rule::EntryNeedsDetail && f.message.contains("bare 'Update")));
    }

    #[test]
    fn entry_needs_detail_todo_slot_is_a_finding_but_quoted_todo_text_is_not() {
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file("- Update to 2.0\n  * reason: TODO", "- Initial package"),
            ),
        ]);
        let options = ValidateOptions {
            entries: 1,
            news_section: Some("## 2.0\n\n- Fix a crash\n"),
            ..Default::default()
        };
        let report = validate(&local, None, &options);
        assert!(report
            .findings
            .iter()
            .any(|f| f.rule == Rule::EntryNeedsDetail
                && f.message.contains("unfilled generation slots")));
        // A bullet quoting upstream TODO text is not a slot: the
        // slot shapes are `reason: TODO` and `TODO: ...`.
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file(
                    "- Update to 2.0\n- Fix the TODO parser",
                    "- Initial package",
                ),
            ),
        ]);
        let report = validate(&local, None, &options);
        assert!(!report
            .findings
            .iter()
            .any(|f| f.rule == Rule::EntryNeedsDetail));
    }

    #[test]
    fn entry_needs_detail_todo_slot_is_a_finding_without_an_update_line() {
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file(
                    "- Fix the crash on startup\n- Upstream highlights (TODO: distill to the user-facing items; drop CI, test-only and non-Linux noise):\n  * TODO: summarize the upstream changes, or state '* No user-visible changes' if the release truly has none",
                    "- Initial package",
                ),
            ),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule == Rule::EntryNeedsDetail
                    && f.message.contains("unfilled generation slots")),
            "findings: {:?}",
            report.findings
        );
        // A `reason: TODO` sub-bullet in a non-update entry is likewise a leftover slot.
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file(
                    "- Fix the crash on startup\n  * reason: TODO",
                    "- Initial package",
                ),
            ),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule == Rule::EntryNeedsDetail
                    && f.message.contains("unfilled generation slots")),
            "findings: {:?}",
            report.findings
        );
    }

    #[test]
    fn entry_needs_detail_flags_an_entry_body_of_only_urls() {
        // A body of bare links carries no human-readable summary:
        // blank lines and bullet markers around the URLs do not
        // count as text.
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file(
                    "- https://github.com/example/foo/releases/tag/v2.0\n- https://github.com/example/foo/compare/v1.0...v2.0",
                    "- Initial package",
                ),
            ),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule == Rule::EntryNeedsDetail && f.message.contains("only URLs")),
            "findings: {:?}",
            report.findings
        );
        // A single angle-bracketed URL and a bare continuation line
        // are the same shape.
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file(
                    "- <https://example.com/foo-2.0-release-notes>\n\n  https://example.com/foo-2.0-changelog",
                    "- Initial package",
                ),
            ),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule == Rule::EntryNeedsDetail && f.message.contains("only URLs")),
            "findings: {:?}",
            report.findings
        );
    }

    #[test]
    fn entry_needs_detail_passes_when_a_url_sits_beside_human_text() {
        // Any human-readable line alongside the URLs is a summary:
        // the link is a pointer, not the whole entry.
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file(
                    "- Fix a crash (boo#123456)\n- https://github.com/example/foo/releases/tag/v2.0",
                    "- Initial package",
                ),
            ),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(
            !report
                .findings
                .iter()
                .any(|f| f.rule == Rule::EntryNeedsDetail),
            "findings: {:?}",
            report.findings
        );
        // A URL with words on its own line is prose, not a bare link.
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file(
                    "- See https://example.com/foo-2.0-notes for details",
                    "- Initial package",
                ),
            ),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(
            !report
                .findings
                .iter()
                .any(|f| f.rule == Rule::EntryNeedsDetail),
            "findings: {:?}",
            report.findings
        );
    }

    #[test]
    fn entry_needs_detail_flags_a_bare_update_with_only_url_bullets() {
        // The most likely real-world shape: a version bump as an
        // update line plus release-note links. Links are not detail,
        // so the bare-update finding fires — once, with its accurate
        // message, not the URL-only one.
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file(
                    "- Update to 2.0\n- https://github.com/example/foo/releases/tag/v2.0",
                    "- Initial package",
                ),
            ),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        let entry_needs_detail: Vec<_> = report
            .findings
            .iter()
            .filter(|f| f.rule == Rule::EntryNeedsDetail)
            .collect();
        assert_eq!(
            entry_needs_detail.len(),
            1,
            "findings: {:?}",
            report.findings
        );
        assert!(
            entry_needs_detail[0].message.contains("bare 'Update"),
            "findings: {:?}",
            report.findings
        );
        // A URL bullet wrapped over two lines joins to one bullet
        // holding two URLs — still not substantive detail.
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file(
                    "- Update to 2.0\n- https://example.com/foo-2.0-notes\n  https://example.com/foo-2.0-changelog",
                    "- Initial package",
                ),
            ),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule == Rule::EntryNeedsDetail && f.message.contains("bare 'Update")),
            "findings: {:?}",
            report.findings
        );
        assert!(
            !report
                .findings
                .iter()
                .any(|f| f.rule == Rule::EntryNeedsDetail && f.message.contains("only URLs")),
            "findings: {:?}",
            report.findings
        );
    }

    #[test]
    fn entry_needs_detail_flags_url_only_bodies_in_other_shapes() {
        // Uppercase schemes, several URLs on one line, numbered
        // lists, parenthesised and spaced-angle URLs are the same
        // shape: a body of bare links, no human-readable summary.
        for body in [
            "- HTTPS://example.com/foo-2.0-notes\n- HTTP://example.com/foo-2.0-changelog",
            "- https://example.com/a https://example.com/b",
            "1. https://example.com/foo-2.0-notes\n2. https://example.com/foo-2.0-changelog",
            "- (https://example.com/foo-2.0-notes)\n- (https://example.com/foo-2.0-changelog)",
            "- < https://example.com/foo-2.0-notes >\n- < https://example.com/foo-2.0-changelog >",
        ] {
            let local = snapshot(&[
                ("foo.spec", SPEC),
                ("foo.changes", &changes_file(body, "- Initial package")),
            ]);
            let report = validate(&local, None, &ValidateOptions::default());
            assert!(
                report
                    .findings
                    .iter()
                    .any(|f| f.rule == Rule::EntryNeedsDetail && f.message.contains("only URLs")),
                "body {body:?} findings: {:?}",
                report.findings
            );
        }
    }

    #[test]
    fn entry_needs_detail_flags_bare_update_in_other_phrasings() {
        // `Update 2.0` (no "to"), `Upgrade to 2.0`,
        // `Bump to 2.0`, and an unbulleted `Update to 2.0` line are
        // update lines too — each fires the bare-update finding on
        // its own. A version-named line keeps the version message.
        // A bare `Update ...` line without a version-like token
        // (`Update the docs`) is not an update line at all.
        for body in [
            "- Update 2.0",
            "- Upgrade to 2.0",
            "- Bump to 2.0",
            "Update to 2.0",
        ] {
            let local = snapshot(&[
                ("foo.spec", SPEC),
                ("foo.changes", &changes_file(body, "- Initial package")),
            ]);
            let report = validate(&local, None, &ValidateOptions::default());
            assert!(
                report
                    .findings
                    .iter()
                    .any(|f| f.rule == Rule::EntryNeedsDetail),
                "body {body:?} findings: {:?}",
                report.findings
            );
        }
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file("- Update 2.0", "- Initial package"),
            ),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule == Rule::EntryNeedsDetail && f.message.contains("bare 'Update")),
            "findings: {:?}",
            report.findings
        );
        // `Update the docs` is not an update line: a bare `update`
        // needs a version-like first token, so it fires no EntryNeedsDetail
        // finding on its own. `updates the docs` is not one either,
        // and a substantive bullet alongside the update line clears EntryNeedsDetail.
        for body in [
            "- Update the docs",
            "- Updates the docs",
            "- Update to 2.0\n- Fix a crash",
        ] {
            let local = snapshot(&[
                ("foo.spec", SPEC),
                ("foo.changes", &changes_file(body, "- Initial package")),
            ]);
            let report = validate(&local, None, &ValidateOptions::default());
            assert!(
                !report
                    .findings
                    .iter()
                    .any(|f| f.rule == Rule::EntryNeedsDetail),
                "body {body:?} findings: {:?}",
                report.findings
            );
        }
    }

    #[test]
    fn entry_needs_detail_url_only_body_pins_wrapped_pairs_and_ignores_empty_bullets() {
        // two wrapped URLs side by side on one line, one
        // layer each of angle brackets and parentheses, and a body
        // of URLs plus a degenerate empty bullet line, are still
        // only URLs.
        for body in [
            "- (https://example.com/a) (https://example.com/b)",
            "- <https://example.com/a> <https://example.com/b>",
            "- https://example.com/a\n- ",
            "- https://example.com/a\n1. ",
            "- https://example.com/a\n1.",
            "- <(https://example.com/a)>",
        ] {
            let local = snapshot(&[
                ("foo.spec", SPEC),
                ("foo.changes", &changes_file(body, "- Initial package")),
            ]);
            let report = validate(&local, None, &ValidateOptions::default());
            assert!(
                report
                    .findings
                    .iter()
                    .any(|f| f.rule == Rule::EntryNeedsDetail && f.message.contains("only URLs")),
                "body {body:?} findings: {:?}",
                report.findings
            );
        }
        // A body of only a degenerate bullet is not a URL-only body.
        let local = snapshot(&[
            ("foo.spec", SPEC),
            ("foo.changes", &changes_file("- ", "- Initial package")),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(
            !report
                .findings
                .iter()
                .any(|f| f.rule == Rule::EntryNeedsDetail && f.message.contains("only URLs")),
            "findings: {:?}",
            report.findings
        );
    }

    #[test]
    fn entry_needs_detail_todo_slot_suppresses_the_url_only_finding() {
        // A URL-only line that itself carries a generation-slot
        // marker is both shapes at once: the TODO finding fires and
        // the URL-only one is suppressed — one EntryNeedsDetail finding per entry.
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file(
                    "- https://example.com/TODO:release-notes",
                    "- Initial package",
                ),
            ),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        let entry_needs_detail: Vec<_> = report
            .findings
            .iter()
            .filter(|f| f.rule == Rule::EntryNeedsDetail)
            .collect();
        assert_eq!(
            entry_needs_detail.len(),
            1,
            "findings: {:?}",
            report.findings
        );
        assert!(
            entry_needs_detail[0]
                .message
                .contains("unfilled generation slots"),
            "findings: {:?}",
            report.findings
        );
    }

    #[test]
    fn license_matches_spec_flags_a_license_change_the_entry_does_not_mention() {
        // the reverse direction — a spec License: tag changed
        // vs the target with an entry that never mentions a license
        // change is a finding. Mentioning the license, by word or
        // by a known license id, covers it.
        let target_spec = SPEC.replace("GPL-3.0-only", "MIT");
        let target = snapshot(&[
            ("foo.spec", &target_spec),
            (
                "foo.changes",
                &changes_file("- Update to 1.0", "- Initial package"),
            ),
            ("foo-2.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
        ]);
        for (body, fires) in [
            ("- Update to 2.0\n  * Fix a crash", true),
            ("- Update to 2.0\n  * Change License to GPL-3.0", false),
            ("- Update to 2.0\n  * Switch to GPL-3.0-only", false),
            ("- Update to 2.0\n  * Change the licence", false),
        ] {
            let local = snapshot(&[
                ("foo.spec", SPEC),
                ("foo.changes", &changes_file_with_newest(body)),
                ("foo-2.0.tar.gz", "binary"),
                ("fix-crash.patch", "diff"),
            ]);
            let report = validate(&local, Some(&target), &ValidateOptions::default());
            assert_eq!(
                report
                    .findings
                    .iter()
                    .any(|f| f.rule == Rule::LicenseMatchesSpec
                        && f.message.contains("does not mention a license change")),
                fires,
                "body {body:?} findings: {:?}",
                report.findings
            );
        }
        // Without a target the reverse direction cannot run.
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file_with_newest("- Update to 2.0\n  * Fix a crash"),
            ),
            ("foo-2.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(
            !report
                .findings
                .iter()
                .any(|f| f.rule == Rule::LicenseMatchesSpec
                    && f.message.contains("does not mention a license change")),
            "findings: {:?}",
            report.findings
        );
    }

    #[test]
    fn license_matches_spec_direction_ignores_a_line_saying_no_change() {
        let target = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file("- Update to 1.0", "- Initial package"),
            ),
        ]);
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file(
                    "- Update to 2.0\n- License unchanged, still GPL-3.0-only",
                    "- Initial package",
                ),
            ),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(!report
            .findings
            .iter()
            .any(|f| f.rule == Rule::LicenseMatchesSpec));
        // The same shape with a real change claim fires.
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file(
                    "- Update to 2.0\n- License change: the license changed",
                    "- Initial package",
                ),
            ),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(report
            .findings
            .iter()
            .any(|f| f.rule == Rule::LicenseMatchesSpec
                && f.message.contains("claims a license change")));
    }

    #[test]
    fn license_matches_spec_licence_spelling_claims_a_change() {
        // The `licence` spelling counts like `license` in both
        // directions: a claim with an unchanged spec License: fires,
        // and a licence-named token the spec does not carry fires.
        let target = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file("- Update to 1.0", "- Initial package"),
            ),
        ]);
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file("- Update to 2.0\n- Change the licence", "- Initial package"),
            ),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(report
            .findings
            .iter()
            .any(|f| f.rule == Rule::LicenseMatchesSpec
                && f.message.contains("claims a license change")));
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file(
                    "- Update to 2.0\n  * Change Licence: GPLv3 -> SEGV-1.1",
                    "- Initial package",
                ),
            ),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(report
            .findings
            .iter()
            .any(|f| f.rule == Rule::LicenseMatchesSpec && f.message.contains("SEGV-1.1")));
    }

    #[test]
    fn changes_file_format_flags_a_star_at_the_top_level_and_an_indented_dash() {
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file(
                    "- Update to 2.0\n* Fix a crash\n  * Sub item\n    - deep detail",
                    "- Initial package",
                ),
            ),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        let bullet_findings: Vec<&Finding> = report
            .findings
            .iter()
            .filter(|f| {
                f.rule == Rule::ChangesFileFormat
                    && (f.message.contains("top level") || f.message.contains("indented"))
            })
            .collect();
        assert_eq!(bullet_findings.len(), 2);
    }

    #[test]
    fn changes_file_format_flags_a_missing_newline_at_end_of_file() {
        // The skill's `--all` end-of-file check: a file whose last
        // line carries no newline is a ChangesFileFormat finding on that line.
        let text = changes_file("- Update to 2.0\n  * Fix a crash", "- Initial package")
            .trim_end_matches('\n')
            .to_string();
        let local = snapshot(&[("foo.spec", SPEC), ("foo.changes", &text)]);
        let report = validate(&local, None, &ValidateOptions::default());
        let eof: Vec<&Finding> = report
            .findings
            .iter()
            .filter(|f| f.rule == Rule::ChangesFileFormat && f.message.contains("missing newline"))
            .collect();
        assert_eq!(eof.len(), 1, "findings: {:?}", report.findings);
        assert_eq!(eof[0].line, 10);
    }

    #[test]
    fn changes_file_format_flags_trailing_blank_lines_at_end_of_file() {
        // The skill's `--all` end-of-file check: blank lines after
        // the last entry are a ChangesFileFormat finding on the last line.
        let text = format!(
            "{}\n",
            changes_file("- Update to 2.0\n  * Fix a crash", "- Initial package")
        );
        let local = snapshot(&[("foo.spec", SPEC), ("foo.changes", &text)]);
        let report = validate(&local, None, &ValidateOptions::default());
        let eof: Vec<&Finding> = report
            .findings
            .iter()
            .filter(|f| {
                f.rule == Rule::ChangesFileFormat && f.message.contains("trailing blank line")
            })
            .collect();
        assert_eq!(eof.len(), 1, "findings: {:?}", report.findings);
        assert_eq!(eof[0].line, 11);
    }

    #[test]
    fn changes_file_format_flags_a_trailing_whitespace_only_line_at_end_of_file() {
        // A last line holding only whitespace is a trailing blank
        // line even before the load normalization collapses it: the
        // file-ending check fires on the raw snapshot text.
        let text = format!(
            "{}   \n",
            changes_file("- Update to 2.0\n  * Fix a crash", "- Initial package")
        );
        let local = snapshot(&[("foo.spec", SPEC), ("foo.changes", &text)]);
        let report = validate(&local, None, &ValidateOptions::default());
        let eof: Vec<&Finding> = report
            .findings
            .iter()
            .filter(|f| {
                f.rule == Rule::ChangesFileFormat && f.message.contains("trailing blank line")
            })
            .collect();
        assert_eq!(eof.len(), 1, "findings: {:?}", report.findings);
    }

    #[test]
    fn changes_file_format_flags_a_newest_entry_whose_body_is_only_blank_lines() {
        // The newest entry carries no content, only the blank line(s) before the next separator.
        let local = snapshot(&[
            ("foo.spec", SPEC),
            ("foo.changes", &changes_file("", "- Initial package")),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule == Rule::ChangesFileFormat
                    && f.message.contains("entry has no body")),
            "findings: {:?}",
            report.findings
        );
    }

    #[test]
    fn changes_file_format_flags_an_entry_over_the_20_line_ceiling() {
        // the ~20-line summarise rule is a check now, over
        // non-blank body lines. 21 lines flag; 20 pass.
        let long_body = (1..=21)
            .map(|n| format!("- Item {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file(&long_body, "- Initial package"),
            ),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule == Rule::ChangesFileFormat
                    && f.message.contains("21 non-blank body lines")
                    && f.message.contains("~20-line ceiling")),
            "findings: {:?}",
            report.findings
        );
        let at_ceiling = (1..=20)
            .map(|n| format!("- Item {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file(&at_ceiling, "- Initial package"),
            ),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(
            !report
                .findings
                .iter()
                .any(|f| f.rule == Rule::ChangesFileFormat && f.message.contains("ceiling")),
            "findings: {:?}",
            report.findings
        );
    }

    #[test]
    fn changes_file_format_flags_a_zero_padded_day_in_the_newest_entry() {
        // the canonical header writes the day space-padded
        // (`Jul  9`); a zero-padded day (`Jul 09`) is a ChangesFileFormat
        // finding on the newest entry, while a space-padded
        // single-digit day passes. An old entry keeps its form —
        // ChangesFileFormat lints the newest entries only.
        let sep = "-".repeat(67);
        let zero_padded = format!(
            "{sep}\nMon Jun 01 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n  * Fix a crash\n\n{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Initial package\n"
        );
        let local = snapshot(&[("foo.spec", SPEC), ("foo.changes", &zero_padded)]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule == Rule::ChangesFileFormat && f.message.contains("zero-padded")),
            "findings: {:?}",
            report.findings
        );
        let space_padded = format!(
            "{sep}\nMon Jun  1 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n  * Fix a crash\n\n{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Initial package\n"
        );
        let local = snapshot(&[("foo.spec", SPEC), ("foo.changes", &space_padded)]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(
            !report
                .findings
                .iter()
                .any(|f| f.rule == Rule::ChangesFileFormat && f.message.contains("zero-padded")),
            "findings: {:?}",
            report.findings
        );
        let old_entry = format!(
            "{sep}\nTue Jun  2 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n  * Fix a crash\n\n{sep}\nThu May 07 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Initial package\n"
        );
        let local = snapshot(&[("foo.spec", SPEC), ("foo.changes", &old_entry)]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(
            !report
                .findings
                .iter()
                .any(|f| f.rule == Rule::ChangesFileFormat && f.message.contains("zero-padded")),
            "findings: {:?}",
            report.findings
        );
    }

    #[test]
    fn entry_author_matches_submitter_flags_an_entry_authored_under_another_name() {
        // the newest entry's author is matched against the
        // resolved submitter identity. A different name and email
        // flags; the same identity, an email that differs only by
        // case, and a name spelled differently with the same email
        // all pass.
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file(
                    "- Update to 2.0\n  * Fix a crash (boo#123456)",
                    "- Initial package",
                ),
            ),
        ]);
        for (expected, fires) in [
            ("John Packager <john@example.com>", true),
            ("Jane Packager <jane@example.com>", false),
            ("Jane Packager <JANE@EXAMPLE.COM>", false),
            ("J Packager <jane@example.com>", false),
            // No `<email>` on the expected side takes the
            // whole-line fallback: the entry still carries its
            // email, so the lines differ and EntryAuthorMatchesSubmitter fires — a
            // name-prefix match must not pass this silently.
            ("Jane Packager", true),
        ] {
            let options = ValidateOptions {
                expected_author: Some(expected),
                ..Default::default()
            };
            let report = validate(&local, None, &options);
            assert_eq!(
                report
                    .findings
                    .iter()
                    .any(|f| f.rule == Rule::EntryAuthorMatchesSubmitter),
                fires,
                "expected {expected:?} findings: {:?}",
                report.findings
            );
        }
        // The no-email fallback: when either side carries no
        // `<email>`, the whole author lines compare. A bare name
        // matches only itself — not by prefix, and not across a
        // one-sided email. (The bare author also trips ChangesFileFormat's
        // full-form rule; this assertion only reads EntryAuthorMatchesSubmitter.)
        let sep = "-".repeat(67);
        let bare_author = format!(
            "{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager\n\n- Update to 2.0\n\n{sep}\nTue May 26 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Initial package\n"
        );
        let local = snapshot(&[("foo.spec", SPEC), ("foo.changes", &bare_author)]);
        for (expected, fires) in [
            ("Jane Packager", false),
            ("Jane Packager <jane@example.com>", true),
        ] {
            let options = ValidateOptions {
                expected_author: Some(expected),
                ..Default::default()
            };
            let report = validate(&local, None, &options);
            assert_eq!(
                report
                    .findings
                    .iter()
                    .any(|f| f.rule == Rule::EntryAuthorMatchesSubmitter),
                fires,
                "expected {expected:?} findings: {:?}",
                report.findings
            );
        }
        // An entry with no parsable header has no author to compare
        // — EntrySequence flags it, EntryAuthorMatchesSubmitter stays silent.
        let sep = "-".repeat(67);
        let bad_header = format!(
            "{sep}\nNot a header\n\n- Update to 2.0\n\n{sep}\nTue May 26 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Initial package\n"
        );
        let local = snapshot(&[("foo.spec", SPEC), ("foo.changes", &bad_header)]);
        let options = ValidateOptions {
            expected_author: Some("John Packager <john@example.com>"),
            ..Default::default()
        };
        let report = validate(&local, None, &options);
        assert!(
            !report
                .findings
                .iter()
                .any(|f| f.rule == Rule::EntryAuthorMatchesSubmitter),
            "findings: {:?}",
            report.findings
        );
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule == Rule::EntrySequence),
            "findings: {:?}",
            report.findings
        );
    }

    #[test]
    fn entry_author_matches_submitter_skips_without_an_identity() {
        // with no resolved identity the rule is skipped with
        // a reason, never passed silently.
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file(
                    "- Update to 2.0\n  * Fix a crash (boo#123456)",
                    "- Initial package",
                ),
            ),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(
            report
                .skipped
                .iter()
                .any(|s| s.rule == Rule::EntryAuthorMatchesSubmitter),
            "skipped: {:?}",
            report.skipped
        );
    }

    #[test]
    fn changes_file_format_flags_a_branch_or_scratch_project_name_in_the_entry() {
        // a branch or scratch-project name in the entry body
        // is a ChangesFileFormat finding, like an SR number — the entry ships in
        // the RPM and outlives the branch.
        for body in [
            "- Update to 2.0 (from home:scarabeus_iv:branches:foo)",
            "- Fix the build in home:scarabeus_iv",
            "- Backport from openSUSE:Factory:branches:foo",
        ] {
            let local = snapshot(&[
                ("foo.spec", SPEC),
                ("foo.changes", &changes_file(body, "- Initial package")),
            ]);
            let report = validate(&local, None, &ValidateOptions::default());
            assert!(
                report
                    .findings
                    .iter()
                    .any(|f| f.rule == Rule::ChangesFileFormat
                        && f.message.contains("branch or scratch project")),
                "body {body:?} findings: {:?}",
                report.findings
            );
        }
        for body in [
            "- Update to 2.0\n  * Fix a crash",
            "- Fix the home directory handling",
            "- Homemade fix for the crash",
        ] {
            let local = snapshot(&[
                ("foo.spec", SPEC),
                ("foo.changes", &changes_file(body, "- Initial package")),
            ]);
            let report = validate(&local, None, &ValidateOptions::default());
            assert!(
                !report
                    .findings
                    .iter()
                    .any(|f| f.rule == Rule::ChangesFileFormat
                        && f.message.contains("branch or scratch project")),
                "body {body:?} findings: {:?}",
                report.findings
            );
        }
    }

    #[test]
    fn spec_change_coverage_flags_an_uncovered_requires_floor() {
        // a same-version spec change that alters the built
        // package needs coverage in the new entry. A Requires floor
        // the entry never mentions flags; naming the dependency, or
        // dependencies generically, covers it.
        let target = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file("- Update to 1.0", "- Initial package"),
            ),
            ("foo-2.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
        ]);
        let local_spec = SPEC.replace(
            "Patch0:         fix-crash.patch\n",
            "Patch0:         fix-crash.patch\nRequires:       libfoo >= 2.0\n",
        );
        for (body, fires) in [
            ("- Fix the crash on startup", true),
            (
                "- Fix the crash on startup\n  * Raise the libfoo requirement",
                false,
            ),
            (
                "- Fix the crash on startup\n  * Update the dependencies",
                false,
            ),
        ] {
            let local = snapshot(&[
                ("foo.spec", &local_spec),
                ("foo.changes", &changes_file_with_newest(body)),
                ("foo-2.0.tar.gz", "binary"),
                ("fix-crash.patch", "diff"),
            ]);
            let report = validate(&local, Some(&target), &ValidateOptions::default());
            assert_eq!(
                report
                    .findings
                    .iter()
                    .any(|f| f.rule == Rule::SpecChangeCoverage),
                fires,
                "body {body:?} findings: {:?}",
                report.findings
            );
        }
    }

    #[test]
    fn spec_change_coverage_flags_an_uncovered_check_section_and_baselibs() {
        // a %check addition and a baselibs.conf addition are
        // spec-only changes too. Mentioning the tests or baselibs
        // covers them.
        let target = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file("- Update to 1.0", "- Initial package"),
            ),
            ("foo-2.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
        ]);
        let local_spec = SPEC.replace("%changelog\n", "%check\nmake test\n\n%changelog\n");
        let local = snapshot(&[
            ("foo.spec", &local_spec),
            (
                "foo.changes",
                &changes_file_with_newest("- Fix the crash on startup"),
            ),
            ("foo-2.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule == Rule::SpecChangeCoverage && f.message.contains("%check")),
            "findings: {:?}",
            report.findings
        );
        let local = snapshot(&[
            ("foo.spec", &local_spec),
            (
                "foo.changes",
                &changes_file_with_newest("- Fix the crash on startup\n  * Run the test suite"),
            ),
            ("foo-2.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(
            !report
                .findings
                .iter()
                .any(|f| f.rule == Rule::SpecChangeCoverage),
            "findings: {:?}",
            report.findings
        );
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file_with_newest("- Fix the crash on startup"),
            ),
            ("foo-2.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
            ("baselibs.conf", ""),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule == Rule::SpecChangeCoverage && f.message.contains("baselibs.conf")),
            "findings: {:?}",
            report.findings
        );
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file_with_newest(
                    "- Fix the crash on startup\n  * Add baselibs.conf for 32-bit",
                ),
            ),
            ("foo-2.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
            ("baselibs.conf", ""),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(
            !report
                .findings
                .iter()
                .any(|f| f.rule == Rule::SpecChangeCoverage),
            "findings: {:?}",
            report.findings
        );
    }

    #[test]
    fn spec_change_coverage_header_words_do_not_cover_requirements() {
        // the coverage text is the new entries' bodies only —
        // the header's author and date words must never satisfy
        // coverage: `Requires: utc` is not covered by `UTC` in the
        // header, `Requires: mon` is not covered by a Monday
        // weekday, and a `%check` addition is not covered by an
        // author named `Test User`.
        let target = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file("- Update to 1.0", "- Initial package"),
            ),
            ("foo-2.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
        ]);
        // `utc`: the header carries `UTC`, the body never names it.
        let local_spec = SPEC.replace(
            "Patch0:         fix-crash.patch\n",
            "Patch0:         fix-crash.patch\nRequires:       utc\n",
        );
        let local = snapshot(&[
            ("foo.spec", &local_spec),
            (
                "foo.changes",
                &changes_file_with_newest("- Fix the crash on startup"),
            ),
            ("foo-2.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule == Rule::SpecChangeCoverage && f.message.contains("utc")),
            "findings: {:?}",
            report.findings
        );
        // `mon` + `%check`: a Monday entry authored by Test User.
        let sep = "-".repeat(67);
        let dated = format!(
            "{sep}\nMon Jun  1 16:31:48 UTC 2026 - Test User <test@example.com>\n\n- Fix the crash on startup\n\n{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 1.0\n\n{sep}\nTue May 26 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Initial package\n"
        );
        let local_spec = SPEC.replace(
            "Patch0:         fix-crash.patch\n",
            "Patch0:         fix-crash.patch\nRequires:       mon\n",
        );
        let local = snapshot(&[
            ("foo.spec", &local_spec),
            ("foo.changes", &dated),
            ("foo-2.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule == Rule::SpecChangeCoverage && f.message.contains("mon")),
            "findings: {:?}",
            report.findings
        );
        let local_spec = SPEC.replace("%changelog\n", "%check\nmake test\n\n%changelog\n");
        let local = snapshot(&[
            ("foo.spec", &local_spec),
            ("foo.changes", &dated),
            ("foo-2.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule == Rule::SpecChangeCoverage && f.message.contains("%check")),
            "findings: {:?}",
            report.findings
        );
    }

    #[test]
    fn spec_change_coverage_a_word_containing_the_dependency_does_not_cover_it() {
        // coverage needs the dependency as a whole word — a
        // body word merely containing it (`library` for `lib`)
        // does not cover the requirement.
        let target = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file("- Update to 1.0", "- Initial package"),
            ),
            ("foo-2.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
        ]);
        let local_spec = SPEC.replace(
            "Patch0:         fix-crash.patch\n",
            "Patch0:         fix-crash.patch\nRequires:       lib\n",
        );
        for (body, fires) in [
            ("- Fix the library crash", true),
            ("- Fix the lib crash", false),
        ] {
            let local = snapshot(&[
                ("foo.spec", &local_spec),
                ("foo.changes", &changes_file_with_newest(body)),
                ("foo-2.0.tar.gz", "binary"),
                ("fix-crash.patch", "diff"),
            ]);
            let report = validate(&local, Some(&target), &ValidateOptions::default());
            assert_eq!(
                report
                    .findings
                    .iter()
                    .any(|f| f.rule == Rule::SpecChangeCoverage),
                fires,
                "body {body:?} findings: {:?}",
                report.findings
            );
        }
    }

    #[test]
    fn spec_change_coverage_build_dependencies_phrase_covers_buildrequires() {
        // a `build-dependencies` phrase (hyphenated) covers a
        // BuildRequires change like the spaced phrase does.
        let target = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file("- Update to 1.0", "- Initial package"),
            ),
            ("foo-2.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
        ]);
        let local_spec = SPEC.replace(
            "Patch0:         fix-crash.patch\n",
            "Patch0:         fix-crash.patch\nBuildRequires:  gcc\n",
        );
        for (body, fires) in [
            ("- Fix the crash on startup", true),
            (
                "- Fix the crash on startup\n  * Update the build-dependencies",
                false,
            ),
            (
                "- Fix the crash on startup\n  * Update the build dependencies",
                false,
            ),
        ] {
            let local = snapshot(&[
                ("foo.spec", &local_spec),
                ("foo.changes", &changes_file_with_newest(body)),
                ("foo-2.0.tar.gz", "binary"),
                ("fix-crash.patch", "diff"),
            ]);
            let report = validate(&local, Some(&target), &ValidateOptions::default());
            assert_eq!(
                report
                    .findings
                    .iter()
                    .any(|f| f.rule == Rule::SpecChangeCoverage),
                fires,
                "body {body:?} findings: {:?}",
                report.findings
            );
        }
    }

    #[test]
    fn spec_change_coverage_baselibs_change_reports_once_across_changes_files() {
        // `baselibs.conf` is a package-level fact — a package
        // with two .changes files reports its addition once, not
        // once per file.
        let bar_spec = SPEC.replace("Name:           foo", "Name:           bar");
        let target = snapshot(&[
            ("foo.spec", SPEC),
            ("bar.spec", &bar_spec),
            (
                "foo.changes",
                &changes_file("- Update to 1.0", "- Initial package"),
            ),
            (
                "bar.changes",
                &changes_file("- Update to 1.0", "- Initial package"),
            ),
            ("foo-2.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
        ]);
        let local = snapshot(&[
            ("foo.spec", SPEC),
            ("bar.spec", &bar_spec),
            (
                "foo.changes",
                &changes_file_with_newest("- Fix the crash on startup"),
            ),
            (
                "bar.changes",
                &changes_file_with_newest("- Fix the crash on startup"),
            ),
            ("foo-2.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
            ("baselibs.conf", ""),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert_eq!(
            report
                .findings
                .iter()
                .filter(
                    |f| f.rule == Rule::SpecChangeCoverage && f.message.contains("baselibs.conf")
                )
                .count(),
            1,
            "findings: {:?}",
            report.findings
        );
    }

    #[test]
    fn spec_change_coverage_skips_a_version_bump_a_missing_entry_and_no_target() {
        // a version bump is the coverage for a version change;
        // with no new entries SubmissionCarriesEntry already reports the missing entry;
        // without a target the rule is skipped with a reason.
        let target_spec = SPEC.replace("Version:        2.0", "Version:        1.0");
        let target = snapshot(&[
            ("foo.spec", &target_spec),
            (
                "foo.changes",
                &changes_file("- Update to 1.0", "- Initial package"),
            ),
            ("foo-1.0.tar.gz", "binary"),
            ("old.patch", "diff"),
        ]);
        let local_spec = SPEC.replace(
            "Patch0:         fix-crash.patch\n",
            "Patch0:         fix-crash.patch\nRequires:       libfoo >= 2.0\n",
        );
        let local = snapshot(&[
            ("foo.spec", &local_spec),
            (
                "foo.changes",
                &changes_file_with_newest("- Fix the crash on startup"),
            ),
            ("foo-2.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(
            !report
                .findings
                .iter()
                .any(|f| f.rule == Rule::SpecChangeCoverage),
            "findings: {:?}",
            report.findings
        );
        let target = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file("- Update to 1.0", "- Initial package"),
            ),
            ("foo-2.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
        ]);
        let local = snapshot(&[
            ("foo.spec", &local_spec),
            (
                "foo.changes",
                &changes_file("- Update to 1.0", "- Initial package"),
            ),
            ("foo-2.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule == Rule::SubmissionCarriesEntry),
            "findings: {:?}",
            report.findings
        );
        assert!(
            !report
                .findings
                .iter()
                .any(|f| f.rule == Rule::SpecChangeCoverage),
            "findings: {:?}",
            report.findings
        );
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(
            report
                .skipped
                .iter()
                .any(|s| s.rule == Rule::SpecChangeCoverage),
            "skipped: {:?}",
            report.skipped
        );
    }

    #[test]
    fn entry_claims_match_diff_flags_a_version_claim_with_no_version_change() {
        // an entry claiming a version bump with no Version
        // change behind it is a finding — the bump did not happen
        // in this diff. An entry without an update line is not a
        // version claim at all.
        let target = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file("- Update to 1.0", "- Initial package"),
            ),
            ("foo-2.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
        ]);
        let local = snapshot(&[
            ("foo.spec", SPEC),
            ("foo.changes", &changes_file_with_newest("- Update to 2.0")),
            ("foo-2.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule == Rule::EntryClaimsMatchDiff
                    && f.message.contains("unchanged vs the target")),
            "findings: {:?}",
            report.findings
        );
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file_with_newest("- Fix the crash on startup"),
            ),
            ("foo-2.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(
            !report
                .findings
                .iter()
                .any(|f| f.rule == Rule::EntryClaimsMatchDiff),
            "findings: {:?}",
            report.findings
        );
    }

    #[test]
    fn entry_claims_match_diff_flags_a_version_claim_that_does_not_match_the_spec() {
        // an update line naming a version the spec does not
        // carry is a finding; naming the spec's Version passes.
        let target_spec = SPEC.replace("Version:        2.0", "Version:        1.0");
        let target = snapshot(&[
            ("foo.spec", &target_spec),
            (
                "foo.changes",
                &changes_file("- Update to 1.0", "- Initial package"),
            ),
            ("foo-1.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
        ]);
        for (body, fires) in [
            ("- Update to 3.0", true),
            ("- Update to 2.0", false),
            ("- Update to latest", false),
        ] {
            let local = snapshot(&[
                ("foo.spec", SPEC),
                ("foo.changes", &changes_file_with_newest(body)),
                ("foo-2.0.tar.gz", "binary"),
                ("fix-crash.patch", "diff"),
            ]);
            let report = validate(&local, Some(&target), &ValidateOptions::default());
            assert_eq!(
                report
                    .findings
                    .iter()
                    .any(|f| f.rule == Rule::EntryClaimsMatchDiff),
                fires,
                "body {body:?} findings: {:?}",
                report.findings
            );
        }
    }

    #[test]
    fn entry_claims_match_diff_version_claim_ignores_a_leading_v() {
        // the claimed version and the spec Version compare by
        // the script's ordering, like UpstreamReleases — a leading `v` on either
        // side is not a difference, and a spec that only gains a
        // `v` prefix has not changed its Version.
        let target_spec = SPEC.replace("Version:        2.0", "Version:        1.0");
        let target = snapshot(&[
            ("foo.spec", &target_spec),
            (
                "foo.changes",
                &changes_file("- Update to 1.0", "- Initial package"),
            ),
            ("foo-1.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
        ]);
        for (spec_version, body) in [
            ("v2.0", "- Update to 2.0"),
            ("2.0", "- Update to v2.0"),
            ("v2.0", "- Update to v2.0"),
        ] {
            let local_spec = SPEC.replace(
                "Version:        2.0",
                &format!("Version:        {spec_version}"),
            );
            let local = snapshot(&[
                ("foo.spec", &local_spec),
                ("foo.changes", &changes_file_with_newest(body)),
                ("foo-2.0.tar.gz", "binary"),
                ("fix-crash.patch", "diff"),
            ]);
            let report = validate(&local, Some(&target), &ValidateOptions::default());
            assert!(
                !report
                    .findings
                    .iter()
                    .any(|f| f.rule == Rule::EntryClaimsMatchDiff),
                "spec {spec_version} body {body:?} findings: {:?}",
                report.findings
            );
        }
        // The unchanged-version arm compares the same way.
        let target_spec = SPEC.replace("Version:        2.0", "Version:        v2.0");
        let target = snapshot(&[
            ("foo.spec", &target_spec),
            (
                "foo.changes",
                &changes_file("- Update to 1.0", "- Initial package"),
            ),
            ("foo-2.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
        ]);
        let local = snapshot(&[
            ("foo.spec", SPEC),
            ("foo.changes", &changes_file_with_newest("- Update to 2.0")),
            ("foo-2.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule == Rule::EntryClaimsMatchDiff
                    && f.message.contains("unchanged vs the target")),
            "findings: {:?}",
            report.findings
        );
    }

    #[test]
    fn entry_claims_match_diff_flags_patch_claims_the_diff_does_not_show() {
        // a patch the entry says is added or dropped must be
        // added or dropped in the file list, and a patch named with
        // no verb must exist in the package or the spec.
        let target = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file("- Update to 1.0", "- Initial package"),
            ),
            ("foo-2.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
            ("old.patch", "diff"),
        ]);
        for (body, extra, expect) in [
            ("- Add ghost.patch", &[][..], Some("carries no such file")),
            (
                "- Add old.patch",
                &[("old.patch", "diff")][..],
                Some("already in the target"),
            ),
            ("- Drop fix-crash.patch", &[][..], Some("still carries it")),
            ("- Drop fix-crash.patch.", &[][..], Some("still carries it")),
            ("- Drop ghost.patch", &[][..], Some("never carried it")),
            (
                "- Fix the crash in ghost.patch",
                &[][..],
                Some("in neither the package directory nor the spec"),
            ),
            ("- Drop old.patch, add new.patch", &[][..], None),
            ("- Fix the crash in fix-crash.patch", &[][..], None),
        ] {
            let newest = changes_file_with_newest(body);
            let mut files: Vec<(&str, &str)> = vec![
                ("foo.spec", SPEC),
                ("foo.changes", &newest),
                ("foo-2.0.tar.gz", "binary"),
                ("fix-crash.patch", "diff"),
                ("new.patch", "diff"),
            ];
            files.extend_from_slice(extra);
            let local = snapshot(&files);
            let report = validate(&local, Some(&target), &ValidateOptions::default());
            match expect {
                Some(part) => assert!(
                    report
                        .findings
                        .iter()
                        .any(|f| f.rule == Rule::EntryClaimsMatchDiff && f.message.contains(part)),
                    "body {body:?} findings: {:?}",
                    report.findings
                ),
                None => assert!(
                    !report
                        .findings
                        .iter()
                        .any(|f| f.rule == Rule::EntryClaimsMatchDiff),
                    "body {body:?} findings: {:?}",
                    report.findings
                ),
            }
        }
    }

    #[test]
    fn entry_claims_match_diff_skips_without_a_target() {
        // without a target there is no diff to check claims
        // against — the rule is skipped with a reason.
        let local = snapshot(&[
            ("foo.spec", SPEC),
            ("foo.changes", &changes_file_with_newest("- Update to 3.0")),
            ("foo-2.0.tar.gz", "binary"),
            ("fix-crash.patch", "diff"),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(
            report
                .skipped
                .iter()
                .any(|s| s.rule == Rule::EntryClaimsMatchDiff),
            "skipped: {:?}",
            report.skipped
        );
        assert!(
            !report
                .findings
                .iter()
                .any(|f| f.rule == Rule::EntryClaimsMatchDiff),
            "findings: {:?}",
            report.findings
        );
    }

    #[test]
    fn bug_references_flags_a_top_level_cve_named_as_not_affected() {
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file(
                    "- Update to 2.0\n- CVE-2026-12345 is not affected by this update",
                    "- Initial package",
                ),
            ),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(report.findings.iter().any(
            |f| f.rule == Rule::BugReferences && f.message.contains("not fixed / not affected")
        ));
    }

    #[test]
    fn bug_references_flags_a_cve_the_entry_says_does_not_affect_the_package() {
        for bullet in [
            "- CVE-2026-12345 does not affect this package",
            "- CVE-2026-12345 doesn't affect this package",
        ] {
            let local = snapshot(&[
                ("foo.spec", SPEC),
                (
                    "foo.changes",
                    &changes_file(&format!("- Update to 2.0\n{bullet}"), "- Initial package"),
                ),
            ]);
            let report = validate(&local, None, &ValidateOptions::default());
            assert!(
                report.findings.iter().any(|f| f.rule == Rule::BugReferences
                    && f.message.contains("not fixed / not affected")),
                "bullet {bullet:?} findings: {:?}",
                report.findings
            );
        }
    }

    #[test]
    fn bug_references_flags_a_pure_security_claim() {
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file("- Update to 2.0\n- Security fixes", "- Initial package"),
            ),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(report
            .findings
            .iter()
            .any(|f| f.rule == Rule::BugReferences && f.message.contains("claims security fixes")));
    }

    #[test]
    fn patches_mentioned_in_changelog_source_exemption_covers_a_patch_named_as_source() {
        let target_spec = SPEC.replace("Version:        2.0", "Version:        1.0");
        let target = snapshot(&[
            ("foo.spec", &target_spec),
            (
                "foo.changes",
                &changes_file("- Update to 1.0", "- Initial package"),
            ),
            ("foo-1.0.tar.gz", "binary"),
            ("old.patch", "diff"),
        ]);
        // Local: old.patch dropped and new.patch added, both named;
        // data.patch added, named only as a Source: — exempt.
        let local_spec = SPEC
            .replace(
                "Patch0:         fix-crash.patch",
                "Patch0:         new.patch",
            )
            .replace(
                "Source0:        foo-2.0.tar.gz",
                "Source0:        foo-2.0.tar.gz\nSource1:        data.patch",
            );
        let local = snapshot(&[
            ("foo.spec", &local_spec),
            (
                "foo.changes",
                &changes_file(
                    "- Update to 2.0\n  * Drop old.patch, add new.patch",
                    "- Initial package",
                ),
            ),
            ("foo-2.0.tar.gz", "binary"),
            ("new.patch", "diff"),
            ("data.patch", "diff"),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(!report
            .findings
            .iter()
            .any(|f| f.rule == Rule::PatchesMentionedInChangelog));
        // Without the Source: declaration the same file is a PatchesMentionedInChangelog
        // finding.
        let local_spec = SPEC.replace(
            "Patch0:         fix-crash.patch",
            "Patch0:         new.patch",
        );
        let local = snapshot(&[
            ("foo.spec", &local_spec),
            (
                "foo.changes",
                &changes_file(
                    "- Update to 2.0\n  * Drop old.patch, add new.patch",
                    "- Initial package",
                ),
            ),
            ("foo-2.0.tar.gz", "binary"),
            ("new.patch", "diff"),
            ("data.patch", "diff"),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(report.findings.iter().any(
            |f| f.rule == Rule::PatchesMentionedInChangelog && f.message.contains("data.patch")
        ));
    }

    #[test]
    fn changes_file_format_entry_count_and_entries_removed() {
        let sep = "-".repeat(67);
        let target = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &format!(
                    "{sep}\nMon May 25 09:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 1.0\n\n{sep}\nSun May 24 09:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Initial package\n"
                ),
            ),
        ]);
        // Local: two new entries on top of the target's two, the
        // older entries byte-identical — only the count fires.
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &format!(
                    "{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n\n{sep}\nTue May 26 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 1.9\n\n{sep}\nMon May 25 09:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 1.0\n\n{sep}\nSun May 24 09:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Initial package\n"
                ),
            ),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(report
            .findings
            .iter()
            .any(|f| f.rule == Rule::ChangesFileFormat
                && f.message.contains("new entries vs the target")));
        assert!(!report.findings.iter().any(
            |f| f.rule == Rule::ChangesFileFormat && f.message.contains("older entry differs")
        ));
        // Local with fewer entries than the target: entries removed.
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &format!(
                    "{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n"
                ),
            ),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(report
            .findings
            .iter()
            .any(|f| f.rule == Rule::ChangesFileFormat && f.message.contains("entries removed")));
    }

    #[test]
    fn entry_sequence_pair_needs_a_matching_date_and_author() {
        // The date matches the entry header but the author does not:
        // a quoted date, not the duplicated-header pair.
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file(
                    "- Update to 2.0\n  * Wed May 27 2026 release",
                    "- Initial package",
                ),
            ),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(!report
            .findings
            .iter()
            .any(|f| f.rule == Rule::EntrySequence && f.message.contains("duplicated-header")));
    }

    #[test]
    fn changes_file_belongs_to_package_macro_source_exempts_its_changes_file() {
        // `foo-2.0.changes` matches no subpackage (the spec names
        // only `foo`), but it is the macro Source: value
        // `%{name}-%{version}.changes` — the FilesReferencedInSpec glob exempts it.
        let spec = SPEC.replace(
            "Source0:        foo-2.0.tar.gz",
            "Source0:        foo-2.0.tar.gz\nSource1:        %{name}-%{version}.changes",
        );
        let local = snapshot(&[
            ("foo.spec", &spec),
            (
                "foo-2.0.changes",
                &changes_file("- Update to 2.0", "- Initial package"),
            ),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(!report
            .findings
            .iter()
            .any(|f| f.rule == Rule::ChangesFileBelongsToPackage));
    }

    #[test]
    fn changes_file_belongs_to_package_macro_built_name_exempts_the_flavor_changes_files() {
        // A `_multibuild` spec whose `Name:` is built from a flavor
        // macro, as in python-uv: `%{origname}%{psuffix}` with
        // `origname` defined and `psuffix` set by the flavor. For the
        // default flavor the package is `python-uv`; for the `test`
        // flavor it is `python-uv-test`. Both `.changes` files match
        // the macro-built name through the ChangesFileBelongsToPackage glob, so neither is
        // flagged — an unresolved macro in `Name:` is never a ChangesFileBelongsToPackage
        // finding.
        let spec = "%global flavor @BUILD_FLAVOR@%{nil}\n%if \"%{flavor}\" == \"test\"\n%define psuffix -test\n%else\n%define psuffix %{nil}\n%endif\n%define origname python-uv\nName:           %{origname}%{psuffix}\nVersion:        2.0\nLicense:        GPL-3.0-only\nSource0:        python-uv-2.0.tar.gz\n%changelog\n";
        let local = snapshot(&[
            ("python-uv.spec", spec),
            (
                "python-uv.changes",
                &changes_file("- Update to 2.0", "- Initial package"),
            ),
            (
                "python-uv-test.changes",
                &changes_file("- Update to 2.0", "- Initial package"),
            ),
        ]);
        let report = validate(&local, None, &ValidateOptions::default());
        assert!(!report
            .findings
            .iter()
            .any(|f| f.rule == Rule::ChangesFileBelongsToPackage));
    }

    #[test]
    fn diff_added_removed_falls_back_to_membership_past_the_lcs_cap() {
        // 2000 x 2000 lines is 4M cells, past the cap: no table is
        // built, and the added/removed lines still come out.
        let old: Vec<String> = (0..2000).map(|i| format!("line {i}")).collect();
        let mut new = old.clone();
        new.push("line 2000".to_string());
        new.remove(0);
        let (added, removed) = diff_added_removed(&old, &new);
        assert_eq!(added, vec!["line 2000".to_string()]);
        assert_eq!(removed, vec!["line 0".to_string()]);
        // Under the cap the LCS path reports the same lines.
        let (added, removed) = diff_added_removed(&old[..10], &new[..10]);
        assert_eq!(added, vec!["line 10".to_string()]);
        assert_eq!(removed, vec!["line 0".to_string()]);
        // Duplicates stay multiplicity-sensitive past the cap: two
        // copies in `old`, one in `new` is one removal, not none —
        // and the reverse is one addition.
        let mut old: Vec<String> = vec!["a".to_string(), "a".to_string()];
        old.extend((0..1998).map(|i| format!("line {i}")));
        let mut new: Vec<String> = vec!["a".to_string()];
        new.extend((0..1998).map(|i| format!("line {i}")));
        new.push("line 2000".to_string());
        let (added, removed) = diff_added_removed(&old, &new);
        assert_eq!(added, vec!["line 2000".to_string()]);
        assert_eq!(removed, vec!["a".to_string()]);
        let mut old: Vec<String> = vec!["a".to_string()];
        old.extend((0..1999).map(|i| format!("line {i}")));
        let mut new: Vec<String> = vec!["a".to_string(), "a".to_string()];
        new.extend((0..1998).map(|i| format!("line {i}")));
        let (added, removed) = diff_added_removed(&old, &new);
        assert_eq!(added, vec!["a".to_string()]);
        assert_eq!(removed, vec!["line 1998".to_string()]);
    }

    #[test]
    fn patches_mentioned_in_changelog_source_exemption_is_exact_not_macro_or_url() {
        // A patch carried as a Source: via a macro or a URL is NOT
        // exempt: factory-auto compares the `Source:` value for
        // exact equality with the filename, so the bot declines
        // it — and the validator flags it too. Only the literal
        // filename is exempt.
        let target_spec = SPEC.replace("Version:        2.0", "Version:        1.0");
        let target = snapshot(&[
            ("foo.spec", &target_spec),
            (
                "foo.changes",
                &changes_file("- Update to 1.0", "- Initial package"),
            ),
            ("foo-1.0.tar.gz", "binary"),
        ]);
        let local_spec = SPEC
            .replace(
                "Patch0:         fix-crash.patch",
                "Patch0:         new.patch",
            )
            .replace(
                "Source0:        foo-2.0.tar.gz",
                "Source0:        foo-2.0.tar.gz\nSource1:        https://example.com/files/data.patch\nSource2:        %{name}-extra.patch",
            );
        let local = snapshot(&[
            ("foo.spec", &local_spec),
            (
                "foo.changes",
                &changes_file(
                    "- Update to 2.0\n  * Drop old.patch, add new.patch",
                    "- Initial package",
                ),
            ),
            ("foo-2.0.tar.gz", "binary"),
            ("new.patch", "diff"),
            ("data.patch", "diff"),
            ("foo-extra.patch", "diff"),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        let mentioned: Vec<&Finding> = report
            .findings
            .iter()
            .filter(|f| f.rule == Rule::PatchesMentionedInChangelog)
            .collect();
        assert_eq!(mentioned.len(), 2, "findings: {:?}", report.findings);
        assert!(mentioned.iter().any(|f| f.message.contains("data.patch")));
        assert!(mentioned
            .iter()
            .any(|f| f.message.contains("foo-extra.patch")));
    }

    /// Prepend one new entry to an existing `.changes` text, leaving
    /// the older entries byte-identical — the shape a submission
    /// has against its target.
    fn prepend_entry(body: &str, rest: &str) -> String {
        let sep = "-".repeat(67);
        format!(
            "{sep}\nTue Jun  2 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n{body}\n\n{rest}"
        )
    }

    #[test]
    fn patches_mentioned_in_changelog_rename_glob_flags_the_new_names_only() {
        // The skill's rename-glob fixture: three patches renamed,
        // the old names dropped literally, the new ones named only
        // as a glob — three added findings, none deleted.
        let spec = "Name:           zoo\nVersion:        2.10.1\nLicense:        GPL-3.0-only\nSource0:        zoo-2.10pl1.tar.gz\nPatch0:         zoo.patch\n%changelog\n";
        let target_changes = changes_file(
            "- Add zoo-64bit-header-check.patch: fix the header check on 64-bit",
            "- Initial package",
        );
        let target = snapshot(&[
            ("zoo.spec", spec),
            ("zoo.changes", &target_changes),
            ("zoo-2.10-CAN-2005-2349.patch", "diff"),
            ("zoo-2.10-security-infinite_loop.patch", "diff"),
            ("zoo-2.10-tempfile.patch", "diff"),
            ("zoo.patch", "diff"),
        ]);
        let local_changes = prepend_entry(
            "- Update to version 2.10.1\n- Drop zoo-2.10-tempfile.patch, zoo-2.10-CAN-2005-2349.patch and\n  zoo-2.10-security-infinite_loop.patch; add the same patches\n  renamed to zoo-2.10.1-*.patch (byte-identical, no content change).",
            &target_changes,
        );
        let local = snapshot(&[
            ("zoo.spec", spec),
            ("zoo.changes", &local_changes),
            ("zoo-2.10.1-CAN-2005-2349.patch", "diff"),
            ("zoo-2.10.1-security-infinite_loop.patch", "diff"),
            ("zoo-2.10.1-tempfile.patch", "diff"),
            ("zoo.patch", "diff"),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        let mentioned: Vec<&Finding> = report
            .findings
            .iter()
            .filter(|f| f.rule == Rule::PatchesMentionedInChangelog)
            .collect();
        assert_eq!(mentioned.len(), 3, "findings: {:?}", report.findings);
        assert!(mentioned
            .iter()
            .all(|f| f.message.contains("is being added")));
    }

    #[test]
    fn patches_mentioned_in_changelog_diff_and_dif_extensions_count() {
        // The skill's diff-dif fixture: x.diff removed, y.dif
        // added, neither mentioned — one deleted, one added.
        let spec = "Name:           zoo\nVersion:        2.10.1\nLicense:        GPL-3.0-only\nSource0:        zoo-2.10pl1.tar.gz\nPatch0:         zoo.patch\n%changelog\n";
        let target_changes = changes_file(
            "- Add zoo-64bit-header-check.patch: fix the header check on 64-bit",
            "- Initial package",
        );
        let target = snapshot(&[
            ("zoo.spec", spec),
            ("zoo.changes", &target_changes),
            ("x.diff", "diff"),
            ("zoo.patch", "diff"),
        ]);
        let local_changes = prepend_entry("- Refresh the fixes", &target_changes);
        let local = snapshot(&[
            ("zoo.spec", spec),
            ("zoo.changes", &local_changes),
            ("y.dif", "diff"),
            ("zoo.patch", "diff"),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        let mentioned: Vec<&Finding> = report
            .findings
            .iter()
            .filter(|f| f.rule == Rule::PatchesMentionedInChangelog)
            .collect();
        assert_eq!(mentioned.len(), 2, "findings: {:?}", report.findings);
        assert!(mentioned
            .iter()
            .any(|f| f.message.contains("x.diff") && f.message.contains("is being deleted")));
        assert!(mentioned
            .iter()
            .any(|f| f.message.contains("y.dif") && f.message.contains("is being added")));
    }

    #[test]
    fn patches_mentioned_in_changelog_mention_in_an_old_entry_does_not_count() {
        // The skill's old-entry-only fixture: the patch name sits
        // only in the untouched older entry — still a finding.
        let spec = "Name:           zoo\nVersion:        2.10.1\nLicense:        GPL-3.0-only\nSource0:        zoo-2.10pl1.tar.gz\nPatch0:         zoo.patch\n%changelog\n";
        let target_changes = changes_file(
            "- Add zoo-64bit-header-check.patch: fix the header check on 64-bit",
            "- Initial package",
        );
        let target = snapshot(&[
            ("zoo.spec", spec),
            ("zoo.changes", &target_changes),
            ("zoo.patch", "diff"),
        ]);
        let local_changes = prepend_entry("- Update to version 2.10.1", &target_changes);
        let local = snapshot(&[
            ("zoo.spec", spec),
            ("zoo.changes", &local_changes),
            ("zoo-64bit-header-check.patch", "diff"),
            ("zoo.patch", "diff"),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        let mentioned: Vec<&Finding> = report
            .findings
            .iter()
            .filter(|f| f.rule == Rule::PatchesMentionedInChangelog)
            .collect();
        assert_eq!(mentioned.len(), 1, "findings: {:?}", report.findings);
        assert!(mentioned[0]
            .message
            .contains("zoo-64bit-header-check.patch"));
    }

    #[test]
    fn patches_mentioned_in_changelog_wrapped_name_carries_the_hint() {
        // The skill's wrapped fixture: the added patch name is
        // split by the 67-column wrap — a finding with the hint.
        let spec = "Name:           zoo\nVersion:        2.10.1\nLicense:        GPL-3.0-only\nSource0:        zoo-2.10pl1.tar.gz\nPatch0:         zoo.patch\n%changelog\n";
        let target_changes = changes_file(
            "- Add zoo-64bit-header-check.patch: fix the header check on 64-bit",
            "- Initial package",
        );
        let target = snapshot(&[
            ("zoo.spec", spec),
            ("zoo.changes", &target_changes),
            ("zoo.patch", "diff"),
        ]);
        let local_changes = prepend_entry(
            "- Add zoo-some-rather-long-descriptive-\n  fix.patch: keep the header check from misfiring on empty archives",
            &target_changes,
        );
        let local = snapshot(&[
            ("zoo.spec", spec),
            ("zoo.changes", &local_changes),
            ("zoo-some-rather-long-descriptive-fix.patch", "diff"),
            ("zoo.patch", "diff"),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        let mentioned: Vec<&Finding> = report
            .findings
            .iter()
            .filter(|f| f.rule == Rule::PatchesMentionedInChangelog)
            .collect();
        assert_eq!(mentioned.len(), 1, "findings: {:?}", report.findings);
        assert!(mentioned[0].message.contains("wrapped across lines"));
    }

    #[test]
    fn patches_mentioned_in_changelog_name_split_at_a_space_carries_the_hint() {
        // A filename holding a space, split at the space: the
        // glued lines do not hold it, the spaced join does.
        let spec = "Name:           zoo\nVersion:        2.10.1\nLicense:        GPL-3.0-only\nSource0:        zoo-2.10pl1.tar.gz\nPatch0:         zoo.patch\n%changelog\n";
        let target_changes = changes_file(
            "- Add zoo-64bit-header-check.patch: fix the header check on 64-bit",
            "- Initial package",
        );
        let target = snapshot(&[
            ("zoo.spec", spec),
            ("zoo.changes", &target_changes),
            ("zoo.patch", "diff"),
        ]);
        let local_changes = prepend_entry("- mention foo\n  bar.patch", &target_changes);
        let local = snapshot(&[
            ("zoo.spec", spec),
            ("zoo.changes", &local_changes),
            ("foo bar.patch", "diff"),
            ("zoo.patch", "diff"),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        let mentioned: Vec<&Finding> = report
            .findings
            .iter()
            .filter(|f| f.rule == Rule::PatchesMentionedInChangelog)
            .collect();
        assert_eq!(mentioned.len(), 1, "findings: {:?}", report.findings);
        assert!(mentioned[0].message.contains("foo bar.patch"));
        assert!(mentioned[0].message.contains("wrapped across lines"));
    }

    fn spec_with(version: &str) -> String {
        format!(
            "Name:           foo\nVersion:        {version}\nLicense:        GPL-3.0-only\nSource0:        foo-{version}.tar.gz\nPatch0:         fix-crash.patch\n%changelog\n"
        )
    }

    /// A two-entry `.changes` file with distinct headers, so the
    /// local newest entry is new against the target's (the plain
    /// `changes_file` helper shares one header pair, which is the
    /// amended-top shape, not the usual one).
    fn changes_file_dated(newest_header: &str, newest_body: &str, older_body: &str) -> String {
        let sep = "-".repeat(67);
        format!(
            "{sep}\n{newest_header}\n\n{newest_body}\n\n{sep}\nTue May 26 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n{older_body}\n"
        )
    }

    const LOCAL_HEADER: &str = "Wed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>";
    const TARGET_HEADER: &str = "Tue May 26 10:00:00 UTC 2026 - Jane Packager <jane@example.com>";

    fn release(version: &str, date: Option<&str>) -> Release {
        Release {
            version: version.to_string(),
            tag: version.to_string(),
            date: date.map(str::to_string),
            object: true,
            flagged: false,
        }
    }

    fn fetched(rels: Vec<Release>) -> UpstreamReleases {
        UpstreamReleases::Fetched {
            releases: rels,
            tag_prefix: None,
        }
    }

    fn upstream_releases(
        local_version: &str,
        target_version: &str,
        local_body: &str,
        target_body: &str,
        releases: Option<UpstreamReleases>,
    ) -> ValidationReport {
        let local = snapshot(&[
            ("foo.spec", &spec_with(local_version)),
            (
                "foo.changes",
                &changes_file_dated(LOCAL_HEADER, local_body, "- Initial package"),
            ),
        ]);
        let target = snapshot(&[
            ("foo.spec", &spec_with(target_version)),
            (
                "foo.changes",
                &changes_file_dated(TARGET_HEADER, target_body, "- Initial package"),
            ),
        ]);
        let options = ValidateOptions {
            releases,
            ..ValidateOptions::default()
        };
        validate(&local, Some(&target), &options)
    }

    fn upstream_releases_findings(report: &ValidationReport) -> Vec<&Finding> {
        report
            .findings
            .iter()
            .filter(|f| f.rule == Rule::UpstreamReleases)
            .collect()
    }

    #[test]
    fn upstream_releases_missing_names_the_crossed_release() {
        let report = upstream_releases(
            "1.2",
            "1.0",
            "- Update to 1.2",
            "- Update to 1.0",
            Some(fetched(vec![
                release("1.0", Some("2026-01-01T00:00:00+00:00")),
                release("1.1", Some("2026-03-01T00:00:00+00:00")),
                release("1.2", Some("2026-05-20T00:00:00+00:00")),
            ])),
        );
        let findings = upstream_releases_findings(&report);
        assert_eq!(findings.len(), 1, "findings: {findings:?}");
        assert!(findings[0].message.contains("1.1"));
        assert!(findings[0].message.contains("never name it"));
    }

    #[test]
    fn upstream_releases_clean_when_every_crossed_release_is_named() {
        let report = upstream_releases(
            "1.2",
            "1.0",
            "- Update to 1.2\n  - Includes 1.1",
            "- Update to 1.0",
            Some(fetched(vec![
                release("1.0", Some("2026-01-01T00:00:00+00:00")),
                release("1.1", Some("2026-03-01T00:00:00+00:00")),
                release("1.2", Some("2026-05-20T00:00:00+00:00")),
            ])),
        );
        assert!(
            upstream_releases_findings(&report).is_empty(),
            "findings: {:?}",
            report.findings
        );
        assert!(
            !report
                .skipped
                .iter()
                .any(|s| s.rule == Rule::UpstreamReleases),
            "skipped: {:?}",
            report.skipped
        );
    }

    #[test]
    fn upstream_releases_repeated_flags_a_version_the_target_already_describes() {
        let report = upstream_releases(
            "1.2",
            "1.0",
            "- Update to 1.2\n- Version 1.1:",
            "- Update to 1.1",
            Some(fetched(vec![
                release("1.0", Some("2026-01-01T00:00:00+00:00")),
                release("1.1", Some("2026-03-01T00:00:00+00:00")),
                release("1.2", Some("2026-05-20T00:00:00+00:00")),
            ])),
        );
        let findings = upstream_releases_findings(&report);
        assert_eq!(findings.len(), 1, "findings: {findings:?}");
        assert!(findings[0].message.contains("1.1"));
        assert!(findings[0].message.contains("already does"));
    }

    #[test]
    fn upstream_releases_older_flags_a_downgrade_and_drops_the_repeats() {
        let report = upstream_releases(
            "1.1",
            "1.2",
            "- Update to 1.1\n- Version 1.2:",
            "- Update to 1.2",
            Some(fetched(vec![
                release("1.1", Some("2026-03-01T00:00:00+00:00")),
                release("1.2", Some("2026-05-20T00:00:00+00:00")),
            ])),
        );
        let findings = upstream_releases_findings(&report);
        assert_eq!(findings.len(), 1, "findings: {findings:?}");
        assert!(findings[0].message.contains("older than"));
        assert!(findings[0]
            .message
            .contains("checkout the target has moved past"));
    }

    #[test]
    fn upstream_releases_skips_without_a_release_list() {
        let report = upstream_releases("1.2", "1.0", "- Update to 1.2", "- Update to 1.0", None);
        assert!(upstream_releases_findings(&report).is_empty());
        assert!(
            report
                .skipped
                .iter()
                .any(|s| s.rule == Rule::UpstreamReleases && s.reason.contains("did not fetch one")),
            "skipped: {:?}",
            report.skipped
        );
    }

    #[test]
    fn upstream_releases_skips_when_the_new_version_is_not_upstream() {
        let report = upstream_releases(
            "1.2",
            "1.0",
            "- Update to 1.2",
            "- Update to 1.0",
            Some(fetched(vec![
                release("1.0", Some("2026-01-01T00:00:00+00:00")),
                release("1.1", Some("2026-03-01T00:00:00+00:00")),
            ])),
        );
        assert!(upstream_releases_findings(&report).is_empty());
        assert!(
            report
                .skipped
                .iter()
                .any(|s| s.rule == Rule::UpstreamReleases
                    && s.reason.contains("not an upstream release")),
            "skipped: {:?}",
            report.skipped
        );
    }

    #[test]
    fn upstream_releases_skips_for_a_snapshot_version() {
        let report = upstream_releases(
            "1.2+git20260527",
            "1.0",
            "- Update to 1.2+git20260527",
            "- Update to 1.0",
            Some(fetched(vec![
                release("1.0", Some("2026-01-01T00:00:00+00:00")),
                release("1.2", Some("2026-05-20T00:00:00+00:00")),
            ])),
        );
        assert!(upstream_releases_findings(&report).is_empty());
        assert!(
            report
                .skipped
                .iter()
                .any(|s| s.rule == Rule::UpstreamReleases && s.reason.contains("snapshot version")),
            "skipped: {:?}",
            report.skipped
        );
    }

    #[test]
    fn upstream_releases_skips_lookup_failures_and_a_missing_upstream() {
        let failed = upstream_releases(
            "1.2",
            "1.0",
            "- Update to 1.2",
            "- Update to 1.0",
            Some(UpstreamReleases::LookupFailed(
                "the forge was unreachable".to_string(),
            )),
        );
        assert!(upstream_releases_findings(&failed).is_empty());
        assert!(
            failed
                .skipped
                .iter()
                .any(|s| s.rule == Rule::UpstreamReleases && s.reason.contains("unreachable")),
            "skipped: {:?}",
            failed.skipped
        );
        let none = upstream_releases(
            "1.2",
            "1.0",
            "- Update to 1.2",
            "- Update to 1.0",
            Some(UpstreamReleases::NoUpstream),
        );
        assert!(upstream_releases_findings(&none).is_empty());
        assert!(
            none.skipped.iter().any(
                |s| s.rule == Rule::UpstreamReleases && s.reason.contains("no upstream to ask")
            ),
            "skipped: {:?}",
            none.skipped
        );
    }

    #[test]
    fn upstream_releases_flagged_releases_cross_only_on_a_flagged_track() {
        // A flagged 1.1-rc.1 between a plain 1.0 and 1.2 is not
        // crossed: neither end of the range is flagged itself.
        let plain = upstream_releases(
            "1.2",
            "1.0",
            "- Update to 1.2",
            "- Update to 1.0",
            Some(fetched(vec![
                release("1.0", Some("2026-01-01T00:00:00+00:00")),
                Release {
                    flagged: true,
                    ..release("1.1-rc.1", Some("2026-03-01T00:00:00+00:00"))
                },
                release("1.2", Some("2026-05-20T00:00:00+00:00")),
            ])),
        );
        assert!(
            upstream_releases_findings(&plain).is_empty(),
            "findings: {:?}",
            plain.findings
        );
        // The same flagged release IS crossed when the new version
        // is flagged too: the range is on the pre-release track.
        let flagged = upstream_releases(
            "1.2-rc.1",
            "1.0",
            "- Update to 1.2-rc.1",
            "- Update to 1.0",
            Some(fetched(vec![
                release("1.0", Some("2026-01-01T00:00:00+00:00")),
                Release {
                    flagged: true,
                    ..release("1.1-rc.1", Some("2026-03-01T00:00:00+00:00"))
                },
                Release {
                    flagged: true,
                    ..release("1.2-rc.1", Some("2026-05-20T00:00:00+00:00"))
                },
            ])),
        );
        let findings = upstream_releases_findings(&flagged);
        assert_eq!(findings.len(), 1, "findings: {findings:?}");
        assert!(findings[0].message.contains("1.1-rc.1"));
    }

    #[test]
    fn upstream_releases_drops_releases_dated_after_the_new_one() {
        let report = upstream_releases(
            "1.2",
            "1.0",
            "- Update to 1.2",
            "- Update to 1.0",
            Some(fetched(vec![
                release("1.0", Some("2026-01-01T00:00:00+00:00")),
                release("1.1", Some("2026-06-01T00:00:00+00:00")),
                release("1.2", Some("2026-05-20T00:00:00+00:00")),
            ])),
        );
        assert!(
            upstream_releases_findings(&report).is_empty(),
            "findings: {:?}",
            report.findings
        );
    }

    #[test]
    fn upstream_releases_filters_to_the_tag_scheme_of_the_new_version() {
        // The `release-1.1` bare tag is crossed only on its own
        // scheme; the new version's tag carries the `v` scheme, so
        // the range crosses nothing.
        let report = upstream_releases(
            "1.2",
            "1.0",
            "- Update to 1.2",
            "- Update to 1.0",
            Some(fetched(vec![
                Release {
                    tag: "v1.0".to_string(),
                    ..release("1.0", Some("2026-01-01T00:00:00+00:00"))
                },
                Release {
                    tag: "release-1.1".to_string(),
                    object: false,
                    ..release("1.1", Some("2026-03-01T00:00:00+00:00"))
                },
                Release {
                    tag: "v1.2".to_string(),
                    ..release("1.2", Some("2026-05-20T00:00:00+00:00"))
                },
            ])),
        );
        assert!(
            upstream_releases_findings(&report).is_empty(),
            "findings: {:?}",
            report.findings
        );
    }

    #[test]
    fn upstream_releases_amended_top_entry_is_the_new_one() {
        // Both files share one header pair, so the local top entry
        // carries the target's header: the version moved, no new
        // header exists, and the top entry is the new one.
        let local = snapshot(&[
            ("foo.spec", &spec_with("1.2")),
            (
                "foo.changes",
                &changes_file("- Update to 1.2", "- Initial package"),
            ),
        ]);
        let target = snapshot(&[
            ("foo.spec", &spec_with("1.0")),
            (
                "foo.changes",
                &changes_file("- Update to 1.1", "- Initial package"),
            ),
        ]);
        let options = ValidateOptions {
            releases: Some(fetched(vec![
                release("1.0", Some("2026-01-01T00:00:00+00:00")),
                release("1.1", Some("2026-03-01T00:00:00+00:00")),
                release("1.2", Some("2026-05-20T00:00:00+00:00")),
            ])),
            ..ValidateOptions::default()
        };
        let report = validate(&local, Some(&target), &options);
        let findings = upstream_releases_findings(&report);
        assert_eq!(findings.len(), 1, "findings: {findings:?}");
        assert!(findings[0].message.contains("1.1"));
    }

    #[test]
    fn upstream_releases_amended_top_entry_does_not_repeat_itself() {
        // Both files share one header pair, so the local top entry
        // is the amended one. Its `- Version 1.1:` heading would
        // read as REPEATED against the target's top entry describing
        // 1.1 — unless the amended header is excluded from `known`.
        let local = snapshot(&[
            ("foo.spec", &spec_with("1.2")),
            (
                "foo.changes",
                &changes_file("- Update to 1.2\n- Version 1.1:", "- Initial package"),
            ),
        ]);
        let target = snapshot(&[
            ("foo.spec", &spec_with("1.0")),
            (
                "foo.changes",
                &changes_file("- Update to 1.1", "- Initial package"),
            ),
        ]);
        let options = ValidateOptions {
            releases: Some(fetched(vec![
                release("1.0", Some("2026-01-01T00:00:00+00:00")),
                release("1.1", Some("2026-03-01T00:00:00+00:00")),
                release("1.2", Some("2026-05-20T00:00:00+00:00")),
            ])),
            ..ValidateOptions::default()
        };
        let report = validate(&local, Some(&target), &options);
        assert!(
            upstream_releases_findings(&report).is_empty(),
            "findings: {:?}",
            report.findings
        );
    }

    #[test]
    fn upstream_releases_older_reports_on_an_empty_changes_file() {
        // No entries at all: the version comparison still reports
        // the downgrade, at line 0.
        let local = snapshot(&[("foo.spec", &spec_with("1.1")), ("foo.changes", "")]);
        let target = snapshot(&[
            ("foo.spec", &spec_with("1.2")),
            (
                "foo.changes",
                &changes_file_dated(TARGET_HEADER, "- Update to 1.2", "- Initial package"),
            ),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        let findings = upstream_releases_findings(&report);
        assert_eq!(findings.len(), 1, "findings: {findings:?}");
        assert!(findings[0].message.contains("older than"));
        assert_eq!(findings[0].line, 0);
    }

    #[test]
    fn upstream_releases_skips_for_a_new_package() {
        let local = snapshot(&[
            ("foo.spec", SPEC),
            (
                "foo.changes",
                &changes_file("- Update to 2.0", "- Initial package"),
            ),
        ]);
        let target = snapshot(&[]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(
            report
                .skipped
                .iter()
                .any(|s| s.rule == Rule::UpstreamReleases && s.reason.contains("new package")),
            "skipped: {:?}",
            report.skipped
        );
    }

    #[test]
    fn upstream_releases_skips_naming_an_unreadable_version() {
        // The script raises UNKNOWN here; the port skips per pair,
        // naming the unreadable Version, instead of silently
        // continuing past the pair.
        let report = upstream_releases(
            "1.0%{?dist}",
            "1.0",
            "- Update to 1.0",
            "- Update to 1.0",
            None,
        );
        let skips: Vec<&Skipped> = report
            .skipped
            .iter()
            .filter(|s| s.rule == Rule::UpstreamReleases)
            .collect();
        assert_eq!(skips.len(), 1, "skipped: {:?}", report.skipped);
        assert!(
            skips[0]
                .reason
                .contains("cannot read the Version of foo.spec"),
            "{}",
            skips[0].reason
        );
        assert!(skips[0].reason.contains("here"), "{}", skips[0].reason);
        assert!(
            skips[0].reason.contains("1.0%{?dist}"),
            "{}",
            skips[0].reason
        );
        assert!(upstream_releases_findings(&report).is_empty());

        // A missing Version tag names the same way.
        let local = snapshot(&[
            (
                "foo.spec",
                "Name:           foo\nLicense:        GPL-3.0-only\nSource0:        foo-1.0.tar.gz\n%changelog\n",
            ),
            (
                "foo.changes",
                &changes_file_dated(LOCAL_HEADER, "- Update to 1.0", "- Initial package"),
            ),
        ]);
        let target = snapshot(&[
            ("foo.spec", &spec_with("1.0")),
            (
                "foo.changes",
                &changes_file_dated(TARGET_HEADER, "- Update to 1.0", "- Initial package"),
            ),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        let skips: Vec<&Skipped> = report
            .skipped
            .iter()
            .filter(|s| s.rule == Rule::UpstreamReleases)
            .collect();
        assert_eq!(skips.len(), 1, "skipped: {:?}", report.skipped);
        assert!(
            skips[0]
                .reason
                .contains("cannot read the Version of foo.spec"),
            "{}",
            skips[0].reason
        );
        assert!(skips[0].reason.contains("None"), "{}", skips[0].reason);
    }

    #[test]
    fn upstream_releases_unreadable_version_in_one_pair_does_not_silence_the_other() {
        // Two pairs: foo's Version is unreadable, bar's has a delta
        // with a crossed release the entries never name. The foo
        // skip names its Version and the bar MISSING still fires.
        let local = snapshot(&[
            ("foo.spec", &spec_with("1.0%{?dist}")),
            (
                "foo.changes",
                &changes_file_dated(LOCAL_HEADER, "- Update to 1.0", "- Initial package"),
            ),
            ("bar.spec", &spec_with("2.0")),
            (
                "bar.changes",
                &changes_file_dated(LOCAL_HEADER, "- Update to 2.0", "- Initial package"),
            ),
        ]);
        let target = snapshot(&[
            ("foo.spec", &spec_with("1.0")),
            (
                "foo.changes",
                &changes_file_dated(TARGET_HEADER, "- Update to 1.0", "- Initial package"),
            ),
            ("bar.spec", &spec_with("1.0")),
            (
                "bar.changes",
                &changes_file_dated(TARGET_HEADER, "- Update to 1.0", "- Initial package"),
            ),
        ]);
        let options = ValidateOptions {
            releases: Some(fetched(vec![
                release("1.0", Some("2026-01-01T00:00:00+00:00")),
                release("1.5", Some("2026-03-01T00:00:00+00:00")),
                release("2.0", Some("2026-05-20T00:00:00+00:00")),
            ])),
            ..ValidateOptions::default()
        };
        let report = validate(&local, Some(&target), &options);
        let skips: Vec<&Skipped> = report
            .skipped
            .iter()
            .filter(|s| s.rule == Rule::UpstreamReleases)
            .collect();
        assert_eq!(skips.len(), 1, "skipped: {:?}", report.skipped);
        assert!(
            skips[0]
                .reason
                .contains("cannot read the Version of foo.spec"),
            "{}",
            skips[0].reason
        );
        let findings = upstream_releases_findings(&report);
        assert_eq!(findings.len(), 1, "findings: {findings:?}");
        assert_eq!(findings[0].file, "bar.changes");
        assert!(
            findings[0].message.contains("1.5"),
            "{}",
            findings[0].message
        );
        assert!(
            findings[0].message.contains("crossed"),
            "{}",
            findings[0].message
        );
    }

    #[test]
    fn upstream_releases_checks_every_pair_against_the_one_fetched_list() {
        // The fetch runs once, for the first spec's upstream; every
        // pair is ranged against that list.
        let local = snapshot(&[
            ("foo.spec", &spec_with("2.0")),
            (
                "foo.changes",
                &changes_file_dated(LOCAL_HEADER, "- Update to 2.0", "- Initial package"),
            ),
            ("bar.spec", &spec_with("3.0")),
            (
                "bar.changes",
                &changes_file_dated(LOCAL_HEADER, "- Update to 3.0", "- Initial package"),
            ),
        ]);
        let target = snapshot(&[
            ("foo.spec", &spec_with("1.0")),
            (
                "foo.changes",
                &changes_file_dated(TARGET_HEADER, "- Update to 1.0", "- Initial package"),
            ),
            ("bar.spec", &spec_with("1.0")),
            (
                "bar.changes",
                &changes_file_dated(TARGET_HEADER, "- Update to 1.0", "- Initial package"),
            ),
        ]);
        let options = ValidateOptions {
            releases: Some(fetched(vec![
                release("1.0", Some("2026-01-01T00:00:00+00:00")),
                release("1.5", Some("2026-02-01T00:00:00+00:00")),
                release("2.0", Some("2026-03-01T00:00:00+00:00")),
                release("2.5", Some("2026-04-01T00:00:00+00:00")),
                release("3.0", Some("2026-05-20T00:00:00+00:00")),
            ])),
            ..ValidateOptions::default()
        };
        let report = validate(&local, Some(&target), &options);
        let findings = upstream_releases_findings(&report);
        let missing: Vec<&Finding> = findings
            .iter()
            .filter(|f| f.message.contains("crossed"))
            .copied()
            .collect();
        assert_eq!(missing.len(), 4, "findings: {findings:?}");
        assert!(missing
            .iter()
            .any(|f| f.file == "foo.changes" && f.message.contains("1.5")));
        assert!(missing
            .iter()
            .any(|f| f.file == "bar.changes" && f.message.contains("1.5")));
        assert!(missing
            .iter()
            .any(|f| f.file == "bar.changes" && f.message.contains("2.0")));
        assert!(missing
            .iter()
            .any(|f| f.file == "bar.changes" && f.message.contains("2.5")));
    }

    #[test]
    fn has_version_delta_gates_the_fetch() {
        // Only a pair the check ranges against a release list
        // fetches: a same-version pair, a downgrade, a snapshot
        // pair, an unreadable pair, a pair with no spec on one
        // side, and a pair with an empty local `.changes` need no
        // release list.
        let pair = |local_version: &str, target_version: &str| {
            (
                snapshot(&[
                    ("foo.spec", &spec_with(local_version)),
                    (
                        "foo.changes",
                        &changes_file_dated(LOCAL_HEADER, "- Update", "- Initial package"),
                    ),
                ]),
                snapshot(&[
                    ("foo.spec", &spec_with(target_version)),
                    (
                        "foo.changes",
                        &changes_file_dated(TARGET_HEADER, "- Update", "- Initial package"),
                    ),
                ]),
            )
        };
        let (local, target) = pair("1.0", "1.0");
        assert!(!has_version_delta(&local, &target));
        let (local, target) = pair("1.0", "1.0.0");
        assert!(!has_version_delta(&local, &target));
        let (local, target) = pair("2.0", "1.0");
        assert!(has_version_delta(&local, &target));
        // A version bump with an empty local `.changes` has no
        // entries to range, so it needs no list either.
        let local = snapshot(&[("foo.spec", &spec_with("2.0")), ("foo.changes", "")]);
        let target = snapshot(&[
            ("foo.spec", &spec_with("1.0")),
            (
                "foo.changes",
                &changes_file_dated(TARGET_HEADER, "- Update", "- Initial package"),
            ),
        ]);
        assert!(!has_version_delta(&local, &target));
        let (local, target) = pair("1.0%{?dist}", "1.0");
        assert!(!has_version_delta(&local, &target));
        // A downgrade resolves as OLDER without a list, and a
        // snapshot pair resolves as a skip without one — neither
        // fetches, even though the versions differ.
        let (local, target) = pair("1.0", "2.0");
        assert!(!has_version_delta(&local, &target));
        let (local, target) = pair("2.0~git20260101", "1.0");
        assert!(!has_version_delta(&local, &target));
        let (local, target) = pair("2.0", "1.0~git20260101");
        assert!(!has_version_delta(&local, &target));
        // A downgrade pair does not fetch on its own, but a real
        // delta in another pair still does.
        let local = snapshot(&[
            ("foo.spec", &spec_with("1.0")),
            (
                "foo.changes",
                &changes_file_dated(LOCAL_HEADER, "- Update", "- Initial package"),
            ),
            ("bar.spec", &spec_with("2.0")),
            (
                "bar.changes",
                &changes_file_dated(LOCAL_HEADER, "- Update", "- Initial package"),
            ),
        ]);
        let target = snapshot(&[
            ("foo.spec", &spec_with("2.0")),
            (
                "foo.changes",
                &changes_file_dated(TARGET_HEADER, "- Update", "- Initial package"),
            ),
            ("bar.spec", &spec_with("1.0")),
            (
                "bar.changes",
                &changes_file_dated(TARGET_HEADER, "- Update", "- Initial package"),
            ),
        ]);
        assert!(has_version_delta(&local, &target));
        let local = snapshot(&[
            ("foo.spec", &spec_with("2.0")),
            (
                "foo.changes",
                &changes_file_dated(LOCAL_HEADER, "- Update", "- Initial package"),
            ),
        ]);
        let target = snapshot(&[(
            "foo.changes",
            &changes_file_dated(TARGET_HEADER, "- Update", "- Initial package"),
        )]);
        assert!(!has_version_delta(&local, &target));
    }

    #[test]
    fn upstream_releases_silent_when_the_version_does_not_change() {
        let report = upstream_releases(
            "1.0",
            "1.0",
            "- Update to 1.0",
            "- Update to 1.0",
            Some(fetched(vec![release(
                "1.0",
                Some("2026-01-01T00:00:00+00:00"),
            )])),
        );
        assert!(upstream_releases_findings(&report).is_empty());
        assert!(
            !report
                .skipped
                .iter()
                .any(|s| s.rule == Rule::UpstreamReleases),
            "skipped: {:?}",
            report.skipped
        );
    }

    #[test]
    fn version_key_orders_releases_like_the_script() {
        assert_eq!(version_key("1.0"), version_key("1.0.0"));
        assert!(version_key("1.0.0") < version_key("1.0.1-rc.1"));
        assert!(version_key("1.0.1-rc.1") < version_key("1.0.1"));
        assert!(version_key("1.0.1") < version_key("1.1"));
        assert!(version_key("1.2rc1") < version_key("1.2"));
        // The script's PRE is `re.I`.
        assert!(version_key("1.0.1.RC1") < version_key("1.0.1"));
    }

    #[test]
    fn find_mentions_skips_versions_inside_longer_numbers() {
        assert_eq!(find_mentions("10.9.98"), vec!["10.9.98"]);
        assert!(find_mentions("1.2-3").is_empty());
        assert_eq!(
            find_mentions("see v1.2 and 1.3"),
            vec!["1.2".to_string(), "1.3".to_string()]
        );
        // A capital `V` is never a mention: the script's MENTION
        // has no `re.I`.
        assert_eq!(find_mentions("see V1.2 and 1.3"), vec!["1.3".to_string()]);
    }

    #[test]
    fn heading_version_ignores_a_dotless_version_like_the_script() {
        // The script's HEADING needs a dotted version
        // (`(\d+(?:\.\d+)+)`), so `- Update to 2:` names nothing
        // there — and nothing here either. A dotless version is
        // found only as a mention inside a dotted lead, as the
        // script's MENTION finds it there.
        assert_eq!(heading_version("- Update to 2:"), None);
        assert_eq!(lead_version("- Update to 2:"), None);
        assert!(heading_versions("- Update to 2:").is_empty());
        assert!(named_versions("- Update to 2:").is_empty());
        assert!(
            named_versions("- Update to 1.3 (with 2):").contains(&version_key("2")),
            "a dotless mention inside a dotted lead still counts"
        );
    }

    #[test]
    fn heading_version_needs_a_terminator_and_lead_does_not() {
        assert_eq!(heading_version("- Update to 1.2:"), Some("1.2".to_string()));
        assert_eq!(
            heading_version("- Update to 1.2 - foo"),
            Some("1.2".to_string())
        );
        assert_eq!(heading_version("- Update to 1.2 and more"), None);
        // A dash with no space before it is no terminator.
        assert_eq!(heading_version("- Update to 1.2- foo"), None);
        assert_eq!(heading_version("- Update to 1.2\u{2014} foo"), None);
        assert_eq!(heading_version("  4.0.7 (released ...)"), None);
        assert_eq!(
            lead_version("  4.0.7 (released ...)"),
            Some("4.0.7".to_string())
        );
    }

    fn scoped_entry_sequence(local_changes: &str, target_changes: &str) -> Vec<Finding> {
        let local = snapshot(&[("foo.spec", SPEC), ("foo.changes", local_changes)]);
        let target = snapshot(&[("foo.spec", SPEC), ("foo.changes", target_changes)]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        let scoped = scope_to_submission(report, &local, Some(&target));
        scoped
            .findings
            .into_iter()
            .filter(|f| f.rule == Rule::EntrySequence)
            .collect()
    }

    #[test]
    fn submission_keeps_a_bad_new_entry() {
        // The new entry's CEST header is unparsable and sits in the
        // added span, so the submission refuses.
        let sep = "-".repeat(67);
        let local_changes = format!(
            "{sep}\nWed May 27 16:31:48 CEST 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n\n{sep}\nTue May 26 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Initial package\n"
        );
        let target_changes = format!(
            "{sep}\nTue May 26 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Initial package\n"
        );
        let entry_sequence = scoped_entry_sequence(&local_changes, &target_changes);
        assert_eq!(entry_sequence.len(), 1, "findings: {entry_sequence:?}");
        assert!(entry_sequence[0].message.contains("header does not parse"));
    }

    #[test]
    fn submission_ignores_timestamp_shaped_old_headers() {
        // The old CET/CEST headers are frozen history: the
        // submission adds a valid new entry over them and the EntrySequence
        // findings on the old entries are not reported.
        let sep = "-".repeat(67);
        let local_changes = format!(
            "{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n\n{sep}\nTue Jun 17 07:57:50 UTC 2025 - Peter Simons <psimons@suse.com>\n\n- Initial package\n\n{sep}\nThu Nov 29 19:06:23 CET 2012 - sbrabec@suse.cz\n\n- Initial package\n\n{sep}\nFri Jun  5 13:38:32 CEST 2009 - coolo@novell.com\n\n- Initial package\n"
        );
        let target_changes = format!(
            "{sep}\nTue Jun 17 07:57:50 UTC 2025 - Peter Simons <psimons@suse.com>\n\n- Initial package\n\n{sep}\nThu Nov 29 19:06:23 CET 2012 - sbrabec@suse.cz\n\n- Initial package\n\n{sep}\nFri Jun  5 13:38:32 CEST 2009 - coolo@novell.com\n\n- Initial package\n"
        );
        let entry_sequence = scoped_entry_sequence(&local_changes, &target_changes);
        assert!(entry_sequence.is_empty(), "findings: {entry_sequence:?}");
    }

    #[test]
    fn submission_refuses_a_foreign_style_old_header() {
        // An old header with no timestamp shape is not frozen
        // history: the source validator cannot read it at all, so
        // its minimal repair is sanctioned and the submission
        // refuses.
        let sep = "-".repeat(67);
        let local_changes = format!(
            "{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n\n{sep}\nSat Apr 14 2007 Tobias Blomberg <t@example.com>\n\n- Initial package\n"
        );
        let target_changes = format!(
            "{sep}\nSat Apr 14 2007 Tobias Blomberg <t@example.com>\n\n- Initial package\n"
        );
        let entry_sequence = scoped_entry_sequence(&local_changes, &target_changes);
        assert_eq!(entry_sequence.len(), 1, "findings: {entry_sequence:?}");
        assert!(entry_sequence[0].message.contains("header does not parse"));
    }

    #[test]
    fn submission_reports_nothing_when_nothing_is_added() {
        // Local and target are identical: no entry is added, so a
        // EntrySequence finding on the old CET header is not part of the
        // submission and is not reported — even though validate
        // flags it before scoping.
        let sep = "-".repeat(67);
        let changes = format!(
            "{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n\n{sep}\nThu Nov 29 19:06:23 CET 2012 - sbrabec@suse.cz\n\n- Initial package\n"
        );
        let local = snapshot(&[("foo.spec", SPEC), ("foo.changes", &changes)]);
        let target = snapshot(&[("foo.spec", SPEC), ("foo.changes", &changes)]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule == Rule::EntrySequence),
            "findings: {:?}",
            report.findings
        );
        let scoped = scope_to_submission(report, &local, Some(&target));
        let entry_sequence: Vec<_> = scoped
            .findings
            .iter()
            .filter(|f| f.rule == Rule::EntrySequence)
            .collect();
        assert!(entry_sequence.is_empty(), "findings: {entry_sequence:?}");
    }

    #[test]
    fn submission_keeps_entries_removed_for_a_removal_only_file() {
        // Deleting the newest entry adds nothing — the suffix
        // match yields no added spans — but the file differs from
        // the target, so it is still part of the submission: the
        // ChangesFileFormat entries-removed finding survives, while the
        // newest-vs-target EntrySequence does not (that entry is old, and its
        // header parses).
        let sep = "-".repeat(67);
        let entry_a = format!(
            "{sep}\nThu May 28 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.1\n\n"
        );
        let entry_b = format!(
            "{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n\n"
        );
        let entry_c = format!(
            "{sep}\nTue May 26 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Initial package\n"
        );
        let local_changes = format!("{entry_b}{entry_c}");
        let target_changes = format!("{entry_a}{entry_b}{entry_c}");
        let local = snapshot(&[("foo.spec", SPEC), ("foo.changes", &local_changes)]);
        let target = snapshot(&[("foo.spec", SPEC), ("foo.changes", &target_changes)]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule == Rule::ChangesFileFormat && f.message.contains("entries removed")),
            "findings: {:?}",
            report.findings
        );
        let scoped = scope_to_submission(report, &local, Some(&target));
        assert!(
            scoped
                .findings
                .iter()
                .any(|f| f.rule == Rule::ChangesFileFormat && f.message.contains("entries removed")),
            "findings: {:?}",
            scoped.findings
        );
        assert!(
            scoped
                .findings
                .iter()
                .all(|f| f.rule != Rule::EntrySequence),
            "findings: {:?}",
            scoped.findings
        );
    }

    #[test]
    fn submission_keeps_a_new_changes_file_with_no_parsable_entries() {
        // A new `.changes` file is the submission whole, even when
        // it parses to zero entries: the empty-file finding (and
        // the first-line finding for a non-empty one) survive.
        let target = snapshot(&[("foo.spec", SPEC)]);
        let local = snapshot(&[("foo.spec", SPEC), ("foo.changes", "")]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        let scoped = scope_to_submission(report, &local, Some(&target));
        assert!(
            scoped
                .findings
                .iter()
                .any(|f| f.rule == Rule::ChangesFileFormat
                    && f.message.contains("empty .changes file")),
            "findings: {:?}",
            scoped.findings
        );
        let local = snapshot(&[("foo.spec", SPEC), ("foo.changes", "not a changes file\n")]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        let scoped = scope_to_submission(report, &local, Some(&target));
        assert!(
            scoped
                .findings
                .iter()
                .any(|f| f.rule == Rule::ChangesFileFormat
                    && f.message.contains("first line is not a separator")),
            "findings: {:?}",
            scoped.findings
        );
        // And the whole-file span itself: a new file whose second
        // entry carries a CEST header keeps that EntrySequence — with empty
        // spans the timestamp-shaped header would be frozen
        // history, so this pins the span value, not just the
        // scope's existence.
        let sep = "-".repeat(67);
        let local_changes = format!(
            "{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n\n{sep}\nTue May 26 10:00:00 CEST 2026 - Jane Packager <jane@example.com>\n\n- Initial package\n"
        );
        let local = snapshot(&[("foo.spec", SPEC), ("foo.changes", &local_changes)]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        let scoped = scope_to_submission(report, &local, Some(&target));
        let entry_sequence: Vec<_> = scoped
            .findings
            .iter()
            .filter(|f| f.rule == Rule::EntrySequence)
            .collect();
        assert_eq!(entry_sequence.len(), 1, "findings: {:?}", scoped.findings);
        assert_eq!(entry_sequence[0].line, 7, "findings: {:?}", scoped.findings);
    }

    #[test]
    fn submission_span_checks_format_lints_to_the_added_entry() {
        // `--entries 5` with one added entry lints five newest
        // entries before scoping; after scoping only the added
        // entry's format finding survives — the zero-padded day in
        // the old entry is frozen history.
        let sep = "-".repeat(67);
        let new_entry = format!(
            "{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n\n"
        );
        let old_entry = format!(
            "{sep}\nTue May 06 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Initial package\n"
        );
        // Both entries carry a zero-padded day; only the new one
        // is the submission's. (The day is zero-padded in the
        // header text, not the parsed date.)
        let new_entry = new_entry.replace("May 27", "May 07");
        let local_changes = format!("{new_entry}{old_entry}");
        let target_changes = old_entry.clone();
        let local = snapshot(&[("foo.spec", SPEC), ("foo.changes", &local_changes)]);
        let target = snapshot(&[("foo.spec", SPEC), ("foo.changes", &target_changes)]);
        let options = ValidateOptions {
            entries: 5,
            ..Default::default()
        };
        let report = validate(&local, Some(&target), &options);
        let zero_padded: Vec<_> = report
            .findings
            .iter()
            .filter(|f| f.rule == Rule::ChangesFileFormat && f.message.contains("zero-padded"))
            .collect();
        assert_eq!(zero_padded.len(), 2, "findings: {:?}", report.findings);
        let scoped = scope_to_submission(report, &local, Some(&target));
        let zero_padded: Vec<_> = scoped
            .findings
            .iter()
            .filter(|f| f.rule == Rule::ChangesFileFormat && f.message.contains("zero-padded"))
            .collect();
        assert_eq!(zero_padded.len(), 1, "findings: {:?}", scoped.findings);
        assert_eq!(zero_padded[0].line, 2, "findings: {:?}", scoped.findings);
    }

    #[test]
    fn submission_keeps_spec_findings_when_it_touches_changes() {
        // A spec finding (SpecHasChangelog: no %changelog line) cannot be
        // span-checked, so it belongs to the submission when the
        // submission touches a `.changes` file.
        let sep = "-".repeat(67);
        let local_changes = format!(
            "{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n\n{sep}\nTue May 26 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Initial package\n"
        );
        let target_changes = format!(
            "{sep}\nTue May 26 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Initial package\n"
        );
        let local = snapshot(&[
            ("foo.spec", SPEC_NO_CHANGELOG),
            ("foo.changes", &local_changes),
        ]);
        let target = snapshot(&[
            ("foo.spec", SPEC_NO_CHANGELOG),
            ("foo.changes", &target_changes),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule == Rule::SpecHasChangelog),
            "findings: {:?}",
            report.findings
        );
        let scoped = scope_to_submission(report, &local, Some(&target));
        assert!(
            scoped
                .findings
                .iter()
                .any(|f| f.rule == Rule::SpecHasChangelog),
            "findings: {:?}",
            scoped.findings
        );
    }

    #[test]
    fn submission_keeps_submission_carries_entry_and_drops_spec_findings_when_nothing_is_added() {
        // Identical trees: no `.changes` file differs, so SubmissionCarriesEntry is the
        // report that the submission is empty — scoping keeps it —
        // while the spec finding on the untouched package drops.
        let sep = "-".repeat(67);
        let changes = format!(
            "{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n"
        );
        let local = snapshot(&[("foo.spec", SPEC_NO_CHANGELOG), ("foo.changes", &changes)]);
        let target = snapshot(&[("foo.spec", SPEC_NO_CHANGELOG), ("foo.changes", &changes)]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule == Rule::SubmissionCarriesEntry),
            "findings: {:?}",
            report.findings
        );
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule == Rule::SpecHasChangelog),
            "findings: {:?}",
            report.findings
        );
        let scoped = scope_to_submission(report, &local, Some(&target));
        assert!(
            scoped
                .findings
                .iter()
                .all(|f| f.rule == Rule::SubmissionCarriesEntry),
            "findings: {:?}",
            scoped.findings
        );
    }

    #[test]
    fn submission_keeps_spec_has_changes_file_when_the_changes_file_is_deleted() {
        // Deleting the package's `.changes` file touches the
        // submission even though no local file carries a scope:
        // SpecHasChangesFile (no matching `.changes` file for the spec) survives
        // instead of the scoped report passing silently.
        let sep = "-".repeat(67);
        let changes = format!(
            "{sep}\nTue May 26 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Initial package\n"
        );
        let local = snapshot(&[("foo.spec", SPEC)]);
        let target = snapshot(&[("foo.spec", SPEC), ("foo.changes", &changes)]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule == Rule::SpecHasChangesFile),
            "findings: {:?}",
            report.findings
        );
        let scoped = scope_to_submission(report, &local, Some(&target));
        assert!(
            scoped
                .findings
                .iter()
                .all(|f| f.rule == Rule::SpecHasChangesFile),
            "findings: {:?}",
            scoped.findings
        );
        assert!(
            !scoped.findings.is_empty(),
            "findings: {:?}",
            scoped.findings
        );
    }

    #[test]
    fn submission_keeps_changes_file_belongs_to_package_when_the_spec_orphans_an_untouched_changes_file(
    ) {
        // ChangesFileBelongsToPackage is a spec-file finding by rule even though its file is
        // a `.changes` name: the spec drops nothing here, but the
        // orphaned `foo-doc.changes` is reported when the submission
        // touches `foo.changes`, like SpecHasChangesFile/SpecHasChangelog/FilesReferencedInSpec/VersionTag.
        let sep = "-".repeat(67);
        let new_entry = format!(
            "{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n\n"
        );
        let old_entry = format!(
            "{sep}\nTue May 26 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Initial package\n"
        );
        let doc_entry = old_entry.clone();
        let local_changes = format!("{new_entry}{old_entry}");
        let local = snapshot(&[
            ("foo.spec", SPEC),
            ("foo.changes", &local_changes),
            ("foo-doc.changes", &doc_entry),
        ]);
        let target = snapshot(&[
            ("foo.spec", SPEC),
            ("foo.changes", &old_entry),
            ("foo-doc.changes", &doc_entry),
        ]);
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule == Rule::ChangesFileBelongsToPackage && f.file == "foo-doc.changes"),
            "findings: {:?}",
            report.findings
        );
        let scoped = scope_to_submission(report, &local, Some(&target));
        assert!(
            scoped
                .findings
                .iter()
                .any(|f| f.rule == Rule::ChangesFileBelongsToPackage && f.file == "foo-doc.changes"),
            "findings: {:?}",
            scoped.findings
        );
    }

    #[test]
    fn submission_refuses_a_descending_pair_whose_upper_entry_is_added() {
        // The new entry is dated older than the entry below it, so
        // the pair is not strictly descending. The finding is
        // attributed to the lower (old) entry's line, but the upper
        // (added) entry's line is carried structurally, so the
        // submission refuses. The newest-vs-target EntrySequence fires too:
        // the local newest is not newer than the target's.
        let sep = "-".repeat(67);
        let local_changes = format!(
            "{sep}\nTue May 26 10:00:00 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n\n{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Initial package\n"
        );
        let target_changes = format!(
            "{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Initial package\n"
        );
        let entry_sequence = scoped_entry_sequence(&local_changes, &target_changes);
        assert_eq!(entry_sequence.len(), 2, "findings: {entry_sequence:?}");
        assert!(
            entry_sequence
                .iter()
                .any(|f| f.message.contains("not strictly descending")),
            "findings: {entry_sequence:?}"
        );
    }

    #[test]
    fn submission_treats_a_unicode_converted_old_entry_as_old() {
        // The old entry's body is Latin-1 locally and UTF-8 in the
        // target; the whole-file normalization transcodes it, so the
        // old entry matches its target twin and is not added — the
        // EntrySequence finding on its CET header is frozen history.
        let dir = tempfile::tempdir().unwrap();
        let local_dir = dir.path().join("local");
        let target_dir = dir.path().join("target");
        std::fs::create_dir_all(&local_dir).unwrap();
        std::fs::create_dir_all(&target_dir).unwrap();
        let sep = "-".repeat(67);
        let new_entry = format!(
            "{sep}\nWed May 27 16:31:48 UTC 2026 - Jane Packager <jane@example.com>\n\n- Update to 2.0\n\n"
        );
        let old_header = "Thu Nov 29 19:06:23 CET 2012 - sbrabec@suse.cz";
        // Local old entry body carries the Latin-1 byte 0xE9.
        let mut local_old = format!("{sep}\n{old_header}\n\n- Update the th").into_bytes();
        local_old.push(0xE9);
        local_old.extend_from_slice(b"\n");
        let mut local_changes = new_entry.into_bytes();
        local_changes.extend_from_slice(&local_old);
        // Target old entry body is the UTF-8 twin.
        let target_changes = format!("{sep}\n{old_header}\n\n- Update the th\u{e9}\n");
        std::fs::write(local_dir.join("foo.spec"), SPEC).unwrap();
        std::fs::write(local_dir.join("foo.changes"), &local_changes).unwrap();
        std::fs::write(target_dir.join("foo.spec"), SPEC).unwrap();
        std::fs::write(target_dir.join("foo.changes"), target_changes).unwrap();
        let local = PackageSnapshot::from_dir(&local_dir).unwrap();
        let target = PackageSnapshot::from_dir(&target_dir).unwrap();
        let report = validate(&local, Some(&target), &ValidateOptions::default());
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule == Rule::EntrySequence),
            "findings: {:?}",
            report.findings
        );
        let scoped = scope_to_submission(report, &local, Some(&target));
        let entry_sequence: Vec<_> = scoped
            .findings
            .iter()
            .filter(|f| f.rule == Rule::EntrySequence)
            .collect();
        assert!(entry_sequence.is_empty(), "findings: {entry_sequence:?}");
    }
}
