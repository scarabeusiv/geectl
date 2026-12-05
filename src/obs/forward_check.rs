//! The forward check: whether a devel package's current sources are
//! already on their way to openSUSE:Factory, and who may forward
//! them when they are not.
//!
//! The decision procedure of the skill's `forward-check.py` and
//! `autoforward-gate.sh`, as typed reads over the leaves that
//! already exist — request search, package/project meta, file
//! listings, package log, link target, Gitea raw files — so the
//! skill stops shelling out to scripts and reads verdicts instead.
//! A forward is filed only on `DUE`, or on `MINE-DECLINED` once the
//! decline is fixed.
//!
//! The verdicts, in the order the decision takes them:
//!
//! - `NOT-LANDED` — your own request to the devel project is still
//!   open; `DEVEL-DECLINED` — it was declined.
//! - `WRONG-DEVEL` — Factory develops the package in another
//!   project, or holds it under another spelling.
//! - `GONE` — the package is no longer in the devel project.
//! - `MINE-OPEN` / `FORWARDED` — an open forward for the hop, yours
//!   or someone else's, current or stale.
//! - `IN-FACTORY` — Factory already holds the devel package's
//!   files.
//! - `FORWARDED` (accepted) — an accepted forward since the last
//!   devel change carries the current sources.
//! - `MINE-DECLINED` / `DECLINED` — a declined forward of the
//!   current sources, yours or someone else's.
//! - Then the role step, from the maintainer/reviewer roles: an
//!   explicit reviewer anywhere gates the forward (`MAINTAINERS`);
//!   a maintainer of the package, or of the project when the package
//!   has none, may forward; anyone else may not (`MAINTAINERS`).
//!   When the role allows it and Factory never held the package:
//!   `NEW-IN-FACTORY`, unless an accepted request of yours created
//!   the devel package — then `DUE`, noting that. When Factory
//!   holds or held it: `FOREIGN-DECLINED` for an older declined
//!   forward of someone else's, else `DUE`.
//! - `UNKNOWN` — a lookup failed; never read as done. A verdict
//!   carrying the reason, not an error, so a batch run stays
//!   useful.
//!
//! Two places the scripts could not decide, the library can. The
//! scripts raised a lookup when they could not tell whether
//! Factory ever held a package (no typed leaf listed deleted
//! revisions); the include-deleted listing answers it here. And a
//! 404 on a file listing is only "gone" when the package meta
//! agrees — a package the meta still names is hidden, not gone,
//! and fails closed instead of reading as absent.
//!
//! Sources are equal when their files are: a linked devel
//! package's srcmd5 also covers the link, so it differs from
//! Factory's for the same files. A forward holds the current
//! sources when its source revision equals the devel srcmd5, or
//! the devel package's files at that revision equal its current
//! files. Listings never expand a link, so a listing that carries
//! `_link` is resolved by hand, up to five links deep; a link with
//! its own `_service` is the exception, its service results in
//! neither listing.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use super::ObsClient;
use super::RequestAction;
use super::RequestSearch;
use super::RequestState;
use super::RevisionSpec;
use crate::error::{ErrorKind, GeectlError};
use crate::gitea::{parse_maintainership, GiteaClient};
use crate::obs_name::valid_obs_name;

/// The Factory project: every forward targets it.
const FACTORY_PROJECT: &str = "openSUSE:Factory";

/// The forward-check verdict for one (devel project, package)
/// pair. The spellings are the script's, so a consumer reading
/// them needs no translation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForwardCheckVerdict {
    /// An open forward carries the current sources, or an accepted
    /// forward since the last devel change does.
    Forwarded,
    /// Your own forward is open.
    MineOpen,
    /// Factory already holds the devel package's files.
    InFactory,
    /// Your forward of the current sources was declined.
    MineDeclined,
    /// Someone else's forward of the current sources was declined.
    Declined,
    /// An older declined forward of someone else's.
    ForeignDeclined,
    /// Your devel request is not accepted yet.
    NotLanded,
    /// Your devel request was declined.
    DevelDeclined,
    /// The package is no longer in the devel project.
    Gone,
    /// Factory develops it elsewhere, or under another spelling.
    WrongDevel,
    /// Yours, not in Factory, and not created by an accepted
    /// request of yours (or Factory deleted it): ask before
    /// submitting it.
    NewInFactory,
    /// Yours to forward.
    Due,
    /// Not yours to forward: the devel maintainers do.
    Maintainers,
    /// A lookup failed; never read as done.
    Unknown,
}

impl ForwardCheckVerdict {
    /// The verdict as the script prints it.
    pub fn as_str(&self) -> &'static str {
        match self {
            ForwardCheckVerdict::Forwarded => "FORWARDED",
            ForwardCheckVerdict::MineOpen => "MINE-OPEN",
            ForwardCheckVerdict::InFactory => "IN-FACTORY",
            ForwardCheckVerdict::MineDeclined => "MINE-DECLINED",
            ForwardCheckVerdict::Declined => "DECLINED",
            ForwardCheckVerdict::ForeignDeclined => "FOREIGN-DECLINED",
            ForwardCheckVerdict::NotLanded => "NOT-LANDED",
            ForwardCheckVerdict::DevelDeclined => "DEVEL-DECLINED",
            ForwardCheckVerdict::Gone => "GONE",
            ForwardCheckVerdict::WrongDevel => "WRONG-DEVEL",
            ForwardCheckVerdict::NewInFactory => "NEW-IN-FACTORY",
            ForwardCheckVerdict::Due => "DUE",
            ForwardCheckVerdict::Maintainers => "MAINTAINERS",
            ForwardCheckVerdict::Unknown => "UNKNOWN",
        }
    }
}

impl std::fmt::Display for ForwardCheckVerdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The forward-check outcome for one (devel project, package)
/// pair: the verdict, the detail line the script printed after it,
/// and the request the verdict names, when one is named.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardCheckResult {
    /// The devel project checked.
    pub project: String,
    /// The package checked.
    pub package: String,
    /// The verdict.
    pub verdict: ForwardCheckVerdict,
    /// The detail line: the request id and state, the decline
    /// reason, or the note, as the script printed it.
    pub detail: String,
    /// The request the verdict names, when one is named.
    pub request_id: Option<u64>,
    /// That request's creator, when one is named.
    pub request_creator: Option<String>,
    /// That request's state, when one is named.
    pub request_state: Option<String>,
    /// Whether that request carries the devel package's current
    /// sources, when the verdict turns on it.
    pub current: Option<bool>,
}

impl ForwardCheckResult {
    /// An `UNKNOWN` verdict carrying the lookup failure, so a batch
    /// run prints the row instead of failing on the package.
    pub fn unknown(project: &str, package: &str, reason: &str) -> Self {
        ForwardCheckResult {
            project: project.to_string(),
            package: package.to_string(),
            verdict: ForwardCheckVerdict::Unknown,
            detail: clean_text(reason, Some(160)),
            request_id: None,
            request_creator: None,
            request_state: None,
            current: None,
        }
    }
}

/// The role the gate assigns the user for one package: whether
/// they may forward it, and why not when they may not.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ForwardRole {
    /// The user may forward it.
    Eligible {
        /// Why: the maintainer scope that qualifies them.
        why: String,
    },
    /// An explicit reviewer is set: nobody forwards unattended.
    Blocked {
        /// The reviewers set, sorted.
        reviewers: Vec<String>,
    },
    /// The package has a maintainer and it is not the user, or
    /// neither package nor project names them.
    NotYours {
        /// Why: who maintains it instead, or that nobody does.
        why: String,
    },
    /// Factory develops the package elsewhere.
    WrongDevel {
        /// The devel project Factory takes it from.
        detail: String,
    },
    /// The roles could not be read: the meta, the project git, or
    /// the git files.
    Unreadable {
        /// What could not be read, and why.
        why: String,
    },
}

/// What Factory ever held of a package.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FactoryHeld {
    /// Factory never held it.
    NeverHeld,
    /// Factory holds it now.
    Held,
    /// Factory held it and deleted it.
    Deleted,
}

/// One devel package and what Factory holds for it: the decision
/// state, carried across the steps so a revision tree is read at
/// most once.
struct Checker<'a> {
    obs: &'a ObsClient<'a>,
    gitea: Option<&'a GiteaClient<'a>>,
    user: &'a str,
    project: &'a str,
    package: &'a str,
    /// The devel package's tree at each source revision asked
    /// about, so a forward's revision is read at most once.
    rev_trees: HashMap<String, Option<ExpandedTree>>,
}

/// A package's sources, expanded: the source md5 of the listing
/// and its (name, md5) file set, `_link` excluded, link chains
/// resolved by hand.
struct ExpandedTree {
    srcmd5: Option<String>,
    files: BTreeSet<(String, Option<String>)>,
}

/// Your own request to the devel package: the latest one not
/// accepted after it was filed.
struct OwnRequest {
    id: u64,
    state: RequestState,
    who: String,
    comment: String,
}

/// One forward for the hop: an open, declined or accepted submit
/// request from the devel project to Factory for the package.
struct HopRequest {
    id: u64,
    creator: String,
    state: RequestState,
    when: String,
    who: String,
    comment: String,
    rev: Option<String>,
}

impl<'a> ObsClient<'a> {
    /// The forward check for one (devel project, package) pair:
    /// the verdict, with the detail line and the request it names.
    /// The full decision procedure: your own devel request, the
    /// Factory devel record, the open and declined forwards, the
    /// Factory copy, and the maintainer roles. `gitea` serves the
    /// git-backed role read; a git-backed project with no Gitea
    /// client reads `UNKNOWN`, never a guess.
    pub fn forward_check(
        &self,
        project: &str,
        package: &str,
        user: &str,
        gitea: Option<&GiteaClient<'_>>,
    ) -> Result<ForwardCheckResult, GeectlError> {
        validate_forward_check_user(user)?;
        for (label, value) in [("project", project), ("package", package)] {
            if !valid_obs_name(value) {
                return Err(GeectlError::new(
                    ErrorKind::InvalidInput,
                    format!("invalid OBS {label} name: {value:?}"),
                ));
            }
        }
        let mut checker = Checker {
            obs: self,
            gitea,
            user,
            project,
            package,
            rev_trees: HashMap::new(),
        };
        checker.decide()
    }

    /// The (project, package) pairs your requests were accepted
    /// into since `since` (`YYYY-MM-DD`): the `--mine` listing.
    /// A request counts when its last state change is at or after
    /// the date; its actions count when they target a project that
    /// is neither `openSUSE:*` nor `home:*` and name a package.
    /// Sorted, deduplicated.
    pub fn forward_check_mine(
        &self,
        user: &str,
        since: &str,
    ) -> Result<Vec<(String, String)>, GeectlError> {
        validate_forward_check_user(user)?;
        if !valid_ymd_date(since) {
            return Err(GeectlError::new(
                ErrorKind::InvalidInput,
                format!("--since takes YYYY-MM-DD: {since:?}"),
            ));
        }
        let search = RequestSearch::new()
            .creators(vec![user.to_string()])
            .states(vec![RequestState::Accepted])
            .types(vec!["submit".to_string()])
            .since(since.to_string());
        let requests = self.search_requests(&search)?;
        let mut found = BTreeSet::new();
        for request in &requests {
            // `--since` matches a history entry at or after the
            // date, so the state change itself is filtered here.
            if request.state.when.as_str() < since {
                continue;
            }
            for action in &request.actions {
                if let RequestAction::Submit {
                    target_project: Some(target_project),
                    target_package: Some(target_package),
                    ..
                } = action
                {
                    if !target_project.is_empty()
                        && !target_package.is_empty()
                        && !target_project.starts_with("openSUSE:")
                        && !target_project.starts_with("home:")
                    {
                        found.insert((target_project.clone(), target_package.clone()));
                    }
                }
            }
        }
        Ok(found.into_iter().collect())
    }
}

/// The account a forward check is judged for: a plain OBS login,
/// as the gate's names are — never empty, never carrying a
/// separator a name cannot hold.
fn validate_forward_check_user(user: &str) -> Result<(), GeectlError> {
    if valid_login(user) {
        Ok(())
    } else {
        Err(GeectlError::new(
            ErrorKind::InvalidInput,
            format!("invalid OBS account: {user:?}"),
        ))
    }
}

/// A plain name: `[A-Za-z0-9][A-Za-z0-9_.-]*` — the gate's `NAME`
/// for logins, reviewers and refs.
fn valid_login(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// A git owner on src.opensuse.org: the gate's owner shape.
fn valid_git_owner(name: &str) -> bool {
    valid_login(name)
}

/// A git repository on src.opensuse.org: the gate's repo shape —
/// the first character is a letter, digit or underscore, the rest
/// may also carry `.`, `+` and `-`.
fn valid_git_repo(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphanumeric() || first == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '+' | '-'))
}

/// A git ref the gate reads: a plain name with no `..` in it.
fn valid_git_ref(name: &str) -> bool {
    valid_login(name) && !name.contains("..")
}

/// Collapse the whitespace runs in third-party text to single
/// spaces and, with a width, truncate to it with an ellipsis —
/// the script's `clean`: the text is sanitized first (escape
/// sequences and smuggling characters stripped), so a decline
/// reason never splits the one-line verdict, and never runs past
/// the width.
pub(crate) fn clean_text(text: &str, width: Option<usize>) -> String {
    let sanitized = sanitize_text(text);
    let collapsed: String = sanitized.split_whitespace().collect::<Vec<_>>().join(" ");
    let Some(width) = width else {
        return collapsed;
    };
    if collapsed.chars().count() <= width {
        return collapsed;
    }
    let mut out: String = collapsed.chars().take(width.saturating_sub(1)).collect();
    out.push('\u{2026}');
    out
}

/// Strip the terminal-escape and Unicode-smuggling characters
/// from third-party text — the script's `_sanitize.sanitize`:
/// ANSI/ECMA-48 escape sequences (CSI, OSC, the C1 single-byte
/// forms, any remaining two-character ESC sequence), C0 controls
/// except tab and newline, DEL, C1 controls, bidi controls and
/// directional marks, zero-width characters, and the Unicode Tags
/// block. Everything else — including non-ASCII names — passes
/// through unchanged. Rust strings cannot hold the
/// surrogateescape C1 bytes, so that class has no counterpart
/// here. An unterminated OSC ends at the end of the line, like
/// the script's, so one crafted line cannot hide the lines
/// after it. A sequence that fails — a CSI with no final byte,
/// an OSC broken by a stray ESC — leaves the bytes it consumed
/// behind, the way the script's regex fails atomically.
fn sanitize_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.peek() {
                Some('[') => {
                    chars.next();
                    strip_csi(&mut chars, &mut out);
                }
                Some(']') => {
                    chars.next();
                    strip_osc(&mut chars, &mut out, true);
                }
                // The two-character rule eats the next character
                // except a newline, which survives.
                Some('\n') => {}
                Some(_) => {
                    chars.next();
                }
                // A lone trailing ESC.
                None => {}
            },
            // The C1 single-byte forms of CSI and OSC. The C1 OSC
            // has no ESC-ST terminator: an ESC inside it is
            // payload, and the sequence runs to the end of the
            // text.
            '\u{9b}' => strip_csi(&mut chars, &mut out),
            '\u{9d}' => strip_osc(&mut chars, &mut out, false),
            c if is_sanitize_stripped(c) => {}
            c => out.push(c),
        }
    }
    out
}

/// Consume a CSI sequence's parameters, intermediates and final
/// byte: the final byte is in `@`..=`~`, and the parameter bytes
/// include the `:` sub-parameter separator. The sequence is only
/// a sequence once its final byte arrives: while it is still
/// open, the bytes it consumed are buffered, and a character
/// that is not a parameter, intermediate or final byte — a
/// newline, or the end of the text — gives them back, the way
/// the script's regex fails atomically and leaves the bytes for
/// the next alternative. The character that ends the sequence
/// survives for the outer loop.
fn strip_csi(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, out: &mut String) {
    let mut kept = String::new();
    while let Some(&c) = chars.peek() {
        match c {
            // Parameter and intermediate bytes: part of the sequence.
            '0'..='9' | ';' | ':' | '<' | '=' | '>' | '?' | ' '..='/' => {
                kept.push(c);
                chars.next();
            }
            // The final byte ends the sequence: it goes, with the
            // bytes it consumed.
            '@'..='~' => {
                chars.next();
                return;
            }
            // Not a CSI after all: the buffered bytes survive.
            _ => {
                rescue(out, &kept);
                return;
            }
        }
    }
    // Unterminated at the end of the text: the bytes survive.
    rescue(out, &kept);
}

/// Consume an OSC sequence's payload up to its terminator: BEL,
/// ST (ESC backslash), or the C1 ST. A sequence that reaches the
/// end of the line or the end of the text is terminated there —
/// its payload goes, and the newline survives — so one crafted
/// line cannot hide the lines after it. Only a stray ESC that is
/// not an ST breaks the sequence: then the payload survives, the
/// way the script's regex fails atomically, and the two-character
/// rule eats the ESC and the character after it. `esc_st` is
/// false for the C1 OSC, which has no ESC-ST terminator: an ESC
/// inside it is payload.
fn strip_osc(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, out: &mut String, esc_st: bool) {
    let mut kept = String::new();
    while let Some(&c) = chars.peek() {
        match c {
            '\x07' | '\u{9c}' => {
                chars.next();
                return;
            }
            '\x1b' if esc_st => {
                chars.next();
                match chars.peek() {
                    Some('\\') => {
                        chars.next();
                        return;
                    }
                    Some('\n') => {
                        // Not an ST: the payload survives, the ESC
                        // goes, and the newline survives.
                        rescue(out, &kept);
                        return;
                    }
                    Some(_) => {
                        // Not an ST: the payload survives, and the
                        // two-character rule eats the ESC and the
                        // character after it.
                        rescue(out, &kept);
                        chars.next();
                        return;
                    }
                    // A lone trailing ESC: the payload survives.
                    None => {
                        rescue(out, &kept);
                        return;
                    }
                }
            }
            // The end of the line terminates the sequence: the
            // payload goes, the newline survives.
            '\n' => return,
            _ => {
                kept.push(c);
                chars.next();
            }
        }
    }
    // The end of the text terminates the sequence: the payload
    // goes.
}

/// The bytes a failed sequence leaves behind, filtered the way
/// the outer loop filters them.
fn rescue(out: &mut String, kept: &str) {
    out.extend(kept.chars().filter(|c| !is_sanitize_stripped(*c)));
}

/// One of the characters `_sanitize.py` strips outright: C0
/// controls except tab and newline, DEL, C1 controls, bidi
/// controls and directional marks, zero-width characters, and
/// the Unicode Tags block.
fn is_sanitize_stripped(c: char) -> bool {
    matches!(c,
        '\u{00}'..='\u{08}' | '\u{0b}'..='\u{1f}'
        | '\u{7f}'
        | '\u{80}'..='\u{9f}'
        | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        | '\u{200e}' | '\u{200f}' | '\u{061c}'
        | '\u{200b}'..='\u{200d}' | '\u{2060}' | '\u{feff}'
        | '\u{e0000}'..='\u{e007f}')
}

/// The spelling key devel-of.sh compares package names by:
/// lowercase, a `python3`/`python3XX` flavour prefix read as
/// `python`, runs of `-`, `_` and `.` collapsed to one `-`.
fn spelling_key(name: &str) -> String {
    let lower = name.to_lowercase();
    let stripped = strip_python3_prefix(&lower);
    let mut out = String::with_capacity(stripped.len());
    let mut last_sep = false;
    for c in stripped.chars() {
        if matches!(c, '-' | '_' | '.') {
            if !last_sep {
                out.push('-');
            }
            last_sep = true;
        } else {
            last_sep = false;
            out.push(c);
        }
    }
    out
}

/// `^python3(?:\.?\d+)?(?=[-_.])` read as `python`: the prefix
/// strips only when a separator follows the version digits, so
/// `python3foo` keeps its name.
fn strip_python3_prefix(lower: &str) -> String {
    let Some(rest) = lower.strip_prefix("python3") else {
        return lower.to_string();
    };
    let bytes = rest.as_bytes();
    let mut idx = 0;
    if bytes.first() == Some(&b'.') {
        idx = 1;
    }
    while idx < bytes.len() && bytes[idx].is_ascii_digit() {
        idx += 1;
    }
    match bytes.get(idx) {
        Some(b'-') | Some(b'_') | Some(b'.') => format!("python{}", &rest[idx..]),
        // No separator after the version digits, but the rest
        // opens with '.': the shell regex backtracks so the '.'
        // itself is the lookahead separator, and only `python3`
        // is replaced — `python3.foo` reads as `python.foo`.
        _ if rest.starts_with('.') => format!("python{rest}"),
        _ => lower.to_string(),
    }
}

// ---------- civil dates ----------
// The day math is the `time` crate's calendar; the `YYYY-MM-DD`
// shapes around it are this module's own policy.

/// The last instant the `time` calendar represents:
/// 9999-12-31T23:59:59Z.
const MAX_UNIX_SECS: u64 = 253402300799;

/// The UTC date of a Unix timestamp, `YYYY-MM-DD`, or `None` when
/// the instant falls outside the `time` calendar (past year 9999):
/// an out-of-range instant fails here instead of saturating to a
/// valid-looking epoch date.
pub(crate) fn ymd_from_unix(secs: u64) -> Option<String> {
    if secs > MAX_UNIX_SECS {
        return None;
    }
    let dt = time::OffsetDateTime::from_unix_timestamp_nanos(secs as i128 * 1_000_000_000).ok()?;
    let date = dt.date();
    Some(format!(
        "{:04}-{:02}-{:02}",
        date.year(),
        date.month() as u8,
        date.day()
    ))
}

/// The UTC date `days` ago, `YYYY-MM-DD`: the `--mine` default
/// cut-off (14 days).
pub(crate) fn ymd_days_ago(days: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // The local clock is clamped to the calendar's range before the
    // subtraction, so the conversion below cannot fail and this
    // stays infallible.
    // The multiplication saturates: a huge `days` clamps to
    // the epoch instead of wrapping in release.
    let secs = now
        .min(MAX_UNIX_SECS)
        .saturating_sub(days.saturating_mul(86_400));
    ymd_from_unix(secs).expect("clamped now minus days is in range")
}

/// A real `YYYY-MM-DD` date: the shape and the ranges, proved by
/// the `time` calendar.
pub(crate) fn valid_ymd_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    if !value
        .bytes()
        .enumerate()
        .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
    {
        return false;
    }
    let year: i32 = value[0..4].parse().unwrap_or(-1);
    let month: u32 = value[5..7].parse().unwrap_or(0);
    let day: u32 = value[8..10].parse().unwrap_or(0);
    let Ok(month) = time::Month::try_from(month as u8) else {
        return false;
    };
    time::Date::from_calendar_date(year, month, day as u8).is_ok()
}

/// The `<link project=".." package=".." rev=".."/>` element of a
/// `_link` file: (project, package, rev). `None` when the file
/// holds no `<link>` element or names no project or package — an
/// unreadable link, never a partial target.
fn parse_link_tag(text: &str) -> Option<(String, String, Option<String>)> {
    let mut rest = text;
    // `<linkage …>` is not a link tag: the script's `<link\b`
    // requires a word boundary here, the same check
    // `parse_directory` uses for element names. A file that
    // holds one before the real `<link>` still resolves.
    while let Some(start) = rest.find("<link") {
        let after = &rest[start + "<link".len()..];
        match after.chars().next() {
            Some(next) if !next.is_whitespace() && next != '/' && next != '>' => {
                rest = after;
            }
            _ => {
                let end = after.find('>')?;
                let tag = &after[..end];
                let project = link_attr(tag, "project")?;
                let package = link_attr(tag, "package")?;
                if project.is_empty() || package.is_empty() {
                    return None;
                }
                let rev = link_attr(tag, "rev").filter(|rev| !rev.is_empty());
                return Some((project, package, rev));
            }
        }
    }
    None
}

/// One `name="value"` attribute of a `<link>` element: the value
/// at a word boundary, so `project=` inside another attribute
/// name never matches.
fn link_attr(tag: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=\"");
    let mut from = 0;
    while let Some(idx) = tag[from..].find(&needle) {
        let at = from + idx;
        let boundary = at == 0
            || !(tag.as_bytes()[at - 1].is_ascii_alphanumeric() || tag.as_bytes()[at - 1] == b'_');
        if boundary {
            let rest = &tag[at + needle.len()..];
            let end = rest.find('"')?;
            return Some(rest[..end].to_string());
        }
        from = at + 1;
    }
    None
}

/// Parse JSON with comments and trailing commas — `workflow.config`
/// as autogits reads it — then parse the cleaned text. A comment
/// runs to the newline (`//`) or the closing `*/` (`/* */`); an
/// unterminated block comment, or JSON that still does not parse,
/// is an error, never a partial config.
fn parse_json_with_comments(text: &str) -> Result<serde_json::Value, GeectlError> {
    let invalid = |detail: String| {
        GeectlError::new(
            ErrorKind::ServerError,
            format!("workflow.config did not parse: {detail}"),
        )
    };
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                out.push(c);
                let mut escaped = false;
                for sc in chars.by_ref() {
                    out.push(sc);
                    if escaped {
                        escaped = false;
                    } else if sc == '\\' {
                        escaped = true;
                    } else if sc == '"' {
                        break;
                    }
                }
            }
            '/' => match chars.peek() {
                Some('/') => {
                    for sc in chars.by_ref() {
                        if sc == '\n' {
                            out.push('\n');
                            break;
                        }
                    }
                }
                Some('*') => {
                    chars.next();
                    let mut closed = false;
                    let mut prev = '\0';
                    for sc in chars.by_ref() {
                        if prev == '*' && sc == '/' {
                            closed = true;
                            break;
                        }
                        prev = sc;
                    }
                    if !closed {
                        return Err(invalid("unterminated comment".to_string()));
                    }
                }
                _ => out.push('/'),
            },
            ',' => {
                // A trailing comma: a comma followed only by
                // whitespace and comments, then `]` or `}`. The
                // lookahead skips comments in the original text,
                // so a comma before a commented `]` still drops.
                let mut ahead = chars.clone();
                let mut next = None;
                while let Some(&peeked) = ahead.peek() {
                    if peeked.is_whitespace() {
                        ahead.next();
                    } else if peeked == '/' {
                        let mut probe = ahead.clone();
                        probe.next();
                        match probe.peek() {
                            Some('/') => {
                                ahead.next();
                                ahead.next();
                                for sc in ahead.by_ref() {
                                    if sc == '\n' {
                                        break;
                                    }
                                }
                            }
                            Some('*') => {
                                ahead.next();
                                ahead.next();
                                let mut closed = false;
                                let mut prev = '\0';
                                for sc in ahead.by_ref() {
                                    if prev == '*' && sc == '/' {
                                        closed = true;
                                        break;
                                    }
                                    prev = sc;
                                }
                                if !closed {
                                    break;
                                }
                            }
                            _ => break,
                        }
                    } else {
                        next = Some(peeked);
                        break;
                    }
                }
                if !matches!(next, Some(']') | Some('}')) {
                    out.push(',');
                }
            }
            _ => out.push(c),
        }
    }
    serde_json::from_str(&out).map_err(|err| invalid(err.to_string()))
}

// ---------- the decision ----------

impl<'a> Checker<'a> {
    /// The full verdict for the package: the decision steps, then
    /// the role step when no earlier step decides.
    fn decide(&mut self) -> Result<ForwardCheckResult, GeectlError> {
        let (own, accepted) = self.one()?;
        if let Some(own) = own {
            if matches!(own.state, RequestState::New | RequestState::Review) {
                return Ok(self.result(
                    ForwardCheckVerdict::NotLanded,
                    format!("{} {}", own.id, own.state.as_str()),
                    Some((
                        own.id,
                        self.user.to_string(),
                        own.state.as_str().to_string(),
                        None,
                    )),
                ));
            }
            if own.state == RequestState::Declined {
                return Ok(self.result(
                    ForwardCheckVerdict::DevelDeclined,
                    format!(
                        "{} by {}: {}",
                        own.id,
                        clean_text(&own.who, None),
                        clean_text(&own.comment, Some(120))
                    ),
                    Some((
                        own.id,
                        self.user.to_string(),
                        own.state.as_str().to_string(),
                        None,
                    )),
                ));
            }
        }
        if let Some(wrong) = self.factory_devel()? {
            return Ok(self.result(ForwardCheckVerdict::WrongDevel, wrong, None));
        }
        let devel = match self.expanded_tree(self.project, self.package, None)? {
            Some(tree) => tree,
            None => {
                return Ok(self.result(
                    ForwardCheckVerdict::Gone,
                    format!("no longer in {}", self.project),
                    None,
                ));
            }
        };
        let reqs = self.forwards(
            vec![
                RequestState::New,
                RequestState::Review,
                RequestState::Declined,
            ],
            None,
        )?;
        for request in &reqs {
            if matches!(request.state, RequestState::New | RequestState::Review) {
                let current = self.carries(&devel, request.rev.as_deref())?;
                let age = if current { "current" } else { "stale" };
                if request.creator == self.user {
                    return Ok(self.result(
                        ForwardCheckVerdict::MineOpen,
                        format!("{} {} {age}", request.id, request.state.as_str()),
                        Some((
                            request.id,
                            request.creator.clone(),
                            request.state.as_str().to_string(),
                            Some(current),
                        )),
                    ));
                }
                return Ok(self.result(
                    ForwardCheckVerdict::Forwarded,
                    format!(
                        "{} by {} {} {age}",
                        request.id,
                        clean_text(&request.creator, None),
                        request.state.as_str()
                    ),
                    Some((
                        request.id,
                        request.creator.clone(),
                        request.state.as_str().to_string(),
                        Some(current),
                    )),
                ));
            }
        }
        let factory = self.expanded_tree(FACTORY_PROJECT, self.package, None)?;
        if let Some(factory) = &factory {
            if factory.files == devel.files {
                return Ok(self.result(ForwardCheckVerdict::InFactory, String::new(), None));
            }
        }
        if factory.is_some() {
            let since = self.last_change()?;
            for request in &self.forwards(vec![RequestState::Accepted], Some(&since))? {
                if request.when.as_str() < since.as_str() {
                    continue;
                }
                if self.carries(&devel, request.rev.as_deref())? {
                    return Ok(self.result(
                        ForwardCheckVerdict::Forwarded,
                        format!(
                            "{} by {} accepted current",
                            request.id,
                            clean_text(&request.creator, None)
                        ),
                        Some((
                            request.id,
                            request.creator.clone(),
                            "accepted".to_string(),
                            Some(true),
                        )),
                    ));
                }
            }
        }
        let mut older: Vec<(&HopRequest, String)> = Vec::new();
        for request in &reqs {
            if request.state != RequestState::Declined {
                continue;
            }
            let why = format!(
                "{} by {}: {}",
                request.id,
                clean_text(&request.who, None),
                clean_text(&request.comment, Some(120))
            );
            if self.carries(&devel, request.rev.as_deref())? {
                let verdict = if request.creator == self.user {
                    ForwardCheckVerdict::MineDeclined
                } else {
                    ForwardCheckVerdict::Declined
                };
                return Ok(self.result(
                    verdict,
                    why,
                    Some((
                        request.id,
                        request.creator.clone(),
                        "declined".to_string(),
                        Some(true),
                    )),
                ));
            }
            older.push((request, why));
        }
        self.role(factory.is_none(), &accepted, &older)
    }

    /// The verdict once the role step has decided it.
    fn role(
        &self,
        factory_absent: bool,
        accepted: &HashSet<u64>,
        older: &[(&HopRequest, String)],
    ) -> Result<ForwardCheckResult, GeectlError> {
        match self.resolve_role()? {
            ForwardRole::WrongDevel { .. } => {
                // The script's role() returns an empty detail here;
                // the early factory_devel check already names the
                // wrong devel when one is recorded.
                Ok(self.result(ForwardCheckVerdict::WrongDevel, String::new(), None))
            }
            ForwardRole::Blocked { .. } => Ok(self.result(
                ForwardCheckVerdict::Maintainers,
                "reviewer role set".to_string(),
                None,
            )),
            ForwardRole::NotYours { .. } => {
                Ok(self.result(ForwardCheckVerdict::Maintainers, String::new(), None))
            }
            ForwardRole::Unreadable { why } => Ok(ForwardCheckResult::unknown(
                self.project,
                self.package,
                &why,
            )),
            ForwardRole::Eligible { .. } => {
                let mut notes: Vec<String> = Vec::new();
                if factory_absent {
                    if !self.yours_new(accepted)? {
                        if self.factory_held()? == FactoryHeld::Deleted {
                            return Ok(self.result(
                                ForwardCheckVerdict::NewInFactory,
                                "deleted from openSUSE:Factory: ask before submitting it again"
                                    .to_string(),
                                None,
                            ));
                        }
                        return Ok(self.result(
                            ForwardCheckVerdict::NewInFactory,
                            "ask before submitting a new package".to_string(),
                            None,
                        ));
                    }
                    notes.push("NEW-IN-FACTORY, created by your request".to_string());
                }
                if let Some((request, why)) = older
                    .iter()
                    .find(|(request, _)| request.creator != self.user)
                {
                    return Ok(self.result(
                        ForwardCheckVerdict::ForeignDeclined,
                        why.clone(),
                        Some((
                            request.id,
                            request.creator.clone(),
                            "declined".to_string(),
                            Some(false),
                        )),
                    ));
                }
                if let Some((request, _)) = older
                    .iter()
                    .find(|(request, _)| request.creator == self.user)
                {
                    notes.push(format!("supersede {} with --supersede", request.id));
                }
                Ok(self.result(ForwardCheckVerdict::Due, notes.join("; "), None))
            }
        }
    }

    /// The result for this package: the verdict, the detail, and
    /// the request the verdict names, when one is named.
    fn result(
        &self,
        verdict: ForwardCheckVerdict,
        detail: String,
        request: Option<(u64, String, String, Option<bool>)>,
    ) -> ForwardCheckResult {
        let (request_id, request_creator, request_state, current) = match request {
            Some((id, creator, state, current)) => (Some(id), Some(creator), Some(state), current),
            None => (None, None, None, None),
        };
        ForwardCheckResult {
            project: self.project.to_string(),
            package: self.package.to_string(),
            verdict,
            detail,
            request_id,
            request_creator,
            request_state,
            current,
        }
    }

    /// Your latest request to the devel package not accepted after
    /// it was filed, and the ids of yours to it that were accepted.
    /// A request counts as pending when it is new, review or
    /// declined and was created after the latest accept landed.
    fn one(&self) -> Result<(Option<OwnRequest>, HashSet<u64>), GeectlError> {
        let search = RequestSearch::new()
            .creators(vec![self.user.to_string()])
            .target_projects(vec![self.project.to_string()])
            .target_packages(vec![self.package.to_string()])
            .states(vec![
                RequestState::New,
                RequestState::Review,
                RequestState::Declined,
                RequestState::Accepted,
                RequestState::Revoked,
                RequestState::Superseded,
            ])
            .types(vec!["submit".to_string()]);
        let requests = self.obs.search_requests(&search)?;
        let landed = requests
            .iter()
            .filter(|request| request.state.name == RequestState::Accepted)
            .map(|request| request.state.when.as_str())
            .max()
            .unwrap_or("");
        let mut pending: Vec<&super::Request> = requests
            .iter()
            .filter(|request| {
                matches!(
                    request.state.name,
                    RequestState::New | RequestState::Review | RequestState::Declined
                ) && request.state.created.as_deref().unwrap_or("") > landed
            })
            .collect();
        pending.sort_by_key(|request| request.id);
        let own = pending.last().map(|request| OwnRequest {
            id: request.id,
            state: request.state.name,
            who: request.state.who.clone(),
            comment: request.state.comment.clone(),
        });
        let accepted = requests
            .iter()
            .filter(|request| request.state.name == RequestState::Accepted)
            .map(|request| request.id)
            .collect();
        Ok((own, accepted))
    }

    /// The forwards for the hop, newest first: submit requests
    /// from the devel project to Factory for the package, in the
    /// given states, with the source revision of the action that
    /// names the hop. A request is a forward only when one action
    /// names the hop; a request for the same package aimed
    /// elsewhere is not one.
    fn forwards(
        &self,
        states: Vec<RequestState>,
        since: Option<&str>,
    ) -> Result<Vec<HopRequest>, GeectlError> {
        let mut search = RequestSearch::new()
            .source_projects(vec![self.project.to_string()])
            .target_projects(vec![FACTORY_PROJECT.to_string()])
            .target_packages(vec![self.package.to_string()])
            .states(states)
            .types(vec!["submit".to_string()]);
        if let Some(since) = since {
            search = search.since(since.to_string());
        }
        let requests = self.obs.search_requests(&search)?;
        let mut out: Vec<HopRequest> = Vec::new();
        for request in &requests {
            let Some(rev) = request.actions.iter().find_map(|action| match action {
                RequestAction::Submit {
                    source_project,
                    source_rev,
                    target_project,
                    target_package,
                    ..
                } if source_project == self.project
                    && target_project.as_deref() == Some(FACTORY_PROJECT)
                    && target_package.as_deref() == Some(self.package) =>
                {
                    Some(source_rev.clone())
                }
                _ => None,
            }) else {
                continue;
            };
            out.push(HopRequest {
                id: request.id,
                creator: request.creator.clone(),
                state: request.state.name,
                when: request.state.when.clone(),
                who: request.state.who.clone(),
                comment: request.state.comment.clone(),
                rev,
            });
        }
        out.sort_by_key(|request| std::cmp::Reverse(request.id));
        Ok(out)
    }

    /// Why Factory takes the package from elsewhere — another
    /// devel project than this one (whose package is no `_link`
    /// to this one), or the package under another spelling — else
    /// `None`.
    fn factory_devel(&self) -> Result<Option<String>, GeectlError> {
        let meta = match self.obs.package_meta(FACTORY_PROJECT, self.package) {
            Ok(meta) => meta,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                // Not in Factory by this name: check the other
                // spellings before calling it new.
                let packages = self.obs.list_packages(FACTORY_PROJECT)?;
                let want = spelling_key(self.package);
                let near: Vec<&str> = packages
                    .iter()
                    .map(String::as_str)
                    .filter(|name| !name.contains(':') && spelling_key(name) == want)
                    .collect();
                if near.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(clean_text(
                    &format!(
                        "NOT IN {} as {}, but it has {} — the same package under another spelling: work on that one, never package it anew",
                        FACTORY_PROJECT,
                        self.package,
                        near.join(" ")
                    ),
                    Some(160),
                )));
            }
            Err(err) => return Err(err),
        };
        let Some((devel_project, devel_package)) = meta.devel else {
            return Ok(None);
        };
        if devel_project == self.project {
            return Ok(None);
        }
        match self.obs.link_target(&devel_project, &devel_package) {
            Ok(Some((link_project, link_package)))
                if link_project == self.project && link_package == self.package =>
            {
                Ok(None)
            }
            Ok(_) => Ok(Some(format!(
                "openSUSE:Factory develops it in {devel_project}"
            ))),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(Some(format!(
                "openSUSE:Factory develops it in {devel_project}"
            ))),
            Err(err) => Err(err),
        }
    }

    /// (srcmd5, files) of a package, expanded, at a revision: the
    /// listing's file set with `_link` resolved by hand — the
    /// target's listing at the pin, local files overlaying it —
    /// up to five links deep. `None` when the package is absent:
    /// a 404 on the listing, with the meta agreeing it is gone.
    /// A package the meta still names is hidden, not gone, and
    /// fails closed instead of reading as absent.
    fn expanded_tree(
        &self,
        project: &str,
        package: &str,
        rev: Option<&RevisionSpec>,
    ) -> Result<Option<ExpandedTree>, GeectlError> {
        let listing = match self.obs.list_files(project, package, rev, false) {
            Ok(listing) => listing,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                if self.obs.has_auth() {
                    match self.obs.package_meta_authenticated(project, package) {
                        Ok(_) => {
                            return Err(GeectlError::new(
                                ErrorKind::ServerError,
                                format!(
                                    "cannot read the files of {project}/{package}: the package is not publicly readable"
                                ),
                            ));
                        }
                        Err(meta_err) if meta_err.kind() == ErrorKind::NotFound => {
                            return Ok(None);
                        }
                        Err(meta_err) => return Err(meta_err),
                    }
                }
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        let mut files: BTreeMap<String, Option<String>> = listing
            .entries
            .iter()
            .map(|entry| (entry.name.clone(), entry.md5.clone()))
            .collect();
        let mut tag = if files.contains_key("_link") {
            Some(self.link_tag(project, package)?)
        } else {
            None
        };
        let mut depth = 0;
        while let Some(tag_text) = tag.take() {
            depth += 1;
            if depth > 5 {
                return Err(GeectlError::new(
                    ErrorKind::ServerError,
                    format!("link chain deeper than 5 in {project}/{package}"),
                ));
            }
            let Some((target_project, target_package, target_rev)) = parse_link_tag(&tag_text)
            else {
                return Err(GeectlError::new(
                    ErrorKind::ServerError,
                    format!("unreadable _link in {project}/{package}"),
                ));
            };
            let rev_spec = target_rev.as_deref().map(RevisionSpec::parse).transpose()?;
            let target = match self.obs.list_files(
                &target_project,
                &target_package,
                rev_spec.as_ref(),
                false,
            ) {
                Ok(listing) => listing,
                Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
                Err(err) => return Err(err),
            };
            let mut merged: BTreeMap<String, Option<String>> = target
                .entries
                .iter()
                .filter(|entry| entry.name != "_link")
                .map(|entry| (entry.name.clone(), entry.md5.clone()))
                .collect();
            for (name, md5) in files.iter().filter(|(name, _)| *name != "_link") {
                merged.insert(name.clone(), md5.clone());
            }
            files = merged;
            tag = if target.entries.iter().any(|entry| entry.name == "_link") {
                Some(self.link_tag(&target_project, &target_package)?)
            } else {
                None
            };
        }
        // The listing's srcmd5 is the revision it shows — the
        // latest revision's, for the unpinned listing — the same
        // value the log read returned.
        Ok(Some(ExpandedTree {
            srcmd5: listing.srcmd5,
            files: files.into_iter().collect(),
        }))
    }

    /// The `_link` element of a package, as text. A 404 propagates:
    /// the file is listed, so a missing read is hidden or a race,
    /// never "no link".
    fn link_tag(&self, project: &str, package: &str) -> Result<String, GeectlError> {
        self.obs.cat(project, package, "_link", None)
    }

    /// Does a forward of source revision `rev` hold the devel
    /// package's current files? A revision equal to the devel
    /// srcmd5 does; any other revision is read at that revision
    /// and compared by files.
    fn carries(&mut self, devel: &ExpandedTree, rev: Option<&str>) -> Result<bool, GeectlError> {
        let Some(rev) = rev.filter(|rev| !rev.is_empty()) else {
            return Ok(false);
        };
        if Some(rev) == devel.srcmd5.as_deref() {
            return Ok(true);
        }
        if let Some(tree) = self.rev_trees.get(rev) {
            return Ok(tree.as_ref().is_some_and(|tree| tree.files == devel.files));
        }
        let spec = RevisionSpec::parse(rev)?;
        let tree = self.expanded_tree(self.project, self.package, Some(&spec))?;
        let current = tree.as_ref().is_some_and(|tree| tree.files == devel.files);
        self.rev_trees.insert(rev.to_string(), tree);
        Ok(current)
    }

    /// The day the devel package's latest revision was committed
    /// (`YYYY-MM-DD`).
    fn last_change(&self) -> Result<String, GeectlError> {
        let entries = self
            .obs
            .package_log(self.project, self.package, None, Some(1))?;
        let Some(when) = entries.first().and_then(|entry| entry.time) else {
            return Err(GeectlError::new(
                ErrorKind::ServerError,
                format!("unreadable {}/{} package log", self.project, self.package),
            ));
        };
        let Some(since) = ymd_from_unix(when) else {
            return Err(GeectlError::new(
                ErrorKind::ServerError,
                format!(
                    "{}/{} package log has an out-of-range timestamp: {when}",
                    self.project, self.package
                ),
            ));
        };
        Ok(since)
    }

    /// Whether an accepted request of yours created the devel
    /// package (its first revision's request) and Factory never
    /// held it.
    fn yours_new(&self, accepted: &HashSet<u64>) -> Result<bool, GeectlError> {
        if accepted.is_empty() {
            return Ok(false);
        }
        let entries = self
            .obs
            .package_log(self.project, self.package, None, None)?;
        let Some(first) = entries.last() else {
            return Ok(false);
        };
        let Some(request_id) = first
            .request_id
            .as_deref()
            .and_then(|id| id.parse::<u64>().ok())
        else {
            return Ok(false);
        };
        if !accepted.contains(&request_id) {
            return Ok(false);
        }
        Ok(self.factory_held()? == FactoryHeld::NeverHeld)
    }

    /// What Factory ever held of the package: the meta says when
    /// it holds it now; the include-deleted listing says when it
    /// held it and deleted it.
    fn factory_held(&self) -> Result<FactoryHeld, GeectlError> {
        match self.obs.package_meta(FACTORY_PROJECT, self.package) {
            Ok(_) => Ok(FactoryHeld::Held),
            Err(err) if err.kind() == ErrorKind::NotFound => {
                match self
                    .obs
                    .list_files(FACTORY_PROJECT, self.package, None, true)
                {
                    Ok(listing) if !listing.entries.is_empty() => Ok(FactoryHeld::Deleted),
                    Ok(_) => Ok(FactoryHeld::NeverHeld),
                    Err(err) if err.kind() == ErrorKind::NotFound => Ok(FactoryHeld::NeverHeld),
                    Err(err) => Err(err),
                }
            }
            Err(err) => Err(err),
        }
    }

    /// The role the gate assigns the user for the package.
    fn resolve_role(&self) -> Result<ForwardRole, GeectlError> {
        let package_meta = match self.obs.package_meta(self.project, self.package) {
            Ok(meta) => meta,
            Err(err) => {
                return Ok(ForwardRole::Unreadable {
                    why: format!(
                        "cannot read the {}/{} package meta: {err}",
                        self.project, self.package
                    ),
                });
            }
        };
        if self.project != FACTORY_PROJECT {
            if let Some(detail) = self.factory_devel()? {
                return Ok(ForwardRole::WrongDevel { detail });
            }
        }
        let project_meta = match self.obs.project_meta(self.project) {
            Ok(meta) => meta,
            Err(err) => {
                return Ok(ForwardRole::Unreadable {
                    why: format!("cannot read the {} project meta: {err}", self.project),
                });
            }
        };
        // The package maintainers are persons only — a group
        // maintainer does not make a user one — while reviewers
        // are persons and groups both, package and project.
        let maints: BTreeSet<String> = package_meta
            .persons
            .iter()
            .filter(|person| person.role == "maintainer")
            .map(|person| person.name.clone())
            .collect();
        let mut reviewers: BTreeSet<String> = BTreeSet::new();
        for meta in [&package_meta.persons, &project_meta.persons] {
            reviewers.extend(
                meta.iter()
                    .filter(|person| person.role == "reviewer")
                    .map(|person| person.name.clone()),
            );
        }
        for meta in [&package_meta.groups, &project_meta.groups] {
            reviewers.extend(
                meta.iter()
                    .filter(|group| group.role == "reviewer")
                    .map(|group| group.name.clone()),
            );
        }
        if let Some(url) = project_meta
            .scmsync
            .as_deref()
            .filter(|url| !url.is_empty())
        {
            return self.git_role(url, &reviewers);
        }
        if !reviewers.is_empty() {
            return Ok(ForwardRole::Blocked {
                reviewers: reviewers.into_iter().collect(),
            });
        }
        if maints.contains(self.user) {
            return Ok(ForwardRole::Eligible {
                why: "package maintainer".to_string(),
            });
        }
        if maints.is_empty() {
            let project_maints: BTreeSet<String> = project_meta
                .persons
                .iter()
                .filter(|person| person.role == "maintainer")
                .map(|person| person.name.clone())
                .collect();
            if project_maints.contains(self.user) {
                return Ok(ForwardRole::Eligible {
                    why: "package unmaintained, project maintainer".to_string(),
                });
            }
            return Ok(ForwardRole::NotYours {
                why: "package unmaintained, not a project maintainer either".to_string(),
            });
        }
        Ok(ForwardRole::NotYours {
            why: "maintained by someone else".to_string(),
        })
    }

    /// The role from the project git the scmsync URL names: the
    /// maintainers in `_maintainership.json` at the branch or
    /// commit its `#fragment` names, and the reviewers in
    /// `workflow.config` beside it, unioned with the OBS
    /// reviewers. A URL or ref outside the shape the gate reads,
    /// a missing maintainership file, or an unparsable one, is
    /// unreadable — never a guess.
    fn git_role(
        &self,
        url: &str,
        obs_reviewers: &BTreeSet<String>,
    ) -> Result<ForwardRole, GeectlError> {
        let unreadable = |why: String| ForwardRole::Unreadable { why };
        // The gate reads `https://src.opensuse.org/<owner>/<repo>`
        // only: anything else — another host, a `scmsync://`
        // scheme, a path past the repo — its maintainers cannot be
        // read. The base is everything before the first `?` or
        // `#`; the ref is the `#fragment` alone.
        let base = url.split(['?', '#']).next().unwrap_or("");
        let base = base.strip_suffix(".git").unwrap_or(base);
        let Some(rest) = base.strip_prefix("https://src.opensuse.org/") else {
            return Ok(unreadable(format!(
                "{} is kept in {url}, whose maintainers this cannot read",
                self.project
            )));
        };
        let Some((owner, repo)) = rest.split_once('/') else {
            return Ok(unreadable(format!(
                "{} is kept in {url}, whose maintainers this cannot read",
                self.project
            )));
        };
        if repo.contains('/') || !valid_git_owner(owner) || !valid_git_repo(repo) {
            return Ok(unreadable(format!(
                "{} is kept in {url}, whose maintainers this cannot read",
                self.project
            )));
        }
        let git_ref = url.split_once('#').map(|(_, fragment)| fragment);
        if let Some(git_ref) = git_ref {
            if !valid_git_ref(git_ref) {
                return Ok(unreadable(format!(
                    "{} is kept in {url}, whose ref this cannot read",
                    self.project
                )));
            }
        }
        let Some(gitea) = self.gitea else {
            return Ok(unreadable(format!(
                "{} is kept in {url}, whose maintainers need a Gitea client to read",
                self.project
            )));
        };
        let at = git_ref.map_or(String::new(), |git_ref| format!(" at {git_ref}"));
        let maintainership = match gitea.raw_file(owner, repo, "_maintainership.json", git_ref) {
            Ok(body) => match parse_maintainership(&body, owner, repo) {
                Ok(maintainership) => maintainership,
                Err(_) => {
                    return Ok(unreadable(format!(
                        "{owner}/{repo}'s _maintainership.json{at} did not parse"
                    )));
                }
            },
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return Ok(unreadable(format!(
                    "{owner}/{repo} has no _maintainership.json{at}"
                )));
            }
            Err(err) => {
                return Ok(unreadable(format!(
                    "cannot read {owner}/{repo}/_maintainership.json{at}: {err}"
                )));
            }
        };
        let workflow = match gitea.raw_file(owner, repo, "workflow.config", git_ref) {
            Ok(body) => match parse_json_with_comments(&body) {
                Ok(value) => Some(value),
                Err(_) => {
                    return Ok(unreadable(format!(
                        "{owner}/{repo}'s workflow.config{at} did not parse"
                    )));
                }
            },
            Err(err) if err.kind() == ErrorKind::NotFound => None,
            Err(err) => {
                return Ok(unreadable(format!(
                    "cannot read {owner}/{repo}/workflow.config{at}: {err}"
                )));
            }
        };
        // The package list when the package has one, else the
        // project list: the file's `""` entry. A list that is not
        // plain logins, or a workflow Reviewers that is not plain
        // names, did not parse.
        let package_list = maintainership
            .packages
            .get(self.package)
            .map(|info| info.names())
            .unwrap_or_default();
        let project_list = maintainership.project_maintainers();
        for name in package_list.iter().chain(project_list.iter()) {
            let bare = name.strip_prefix('@').unwrap_or(name.as_str());
            if !valid_login(bare) {
                return Ok(unreadable(format!(
                    "{owner}/{repo}'s _maintainership.json{at} did not parse"
                )));
            }
        }
        let maints: BTreeSet<String> = if package_list.is_empty() {
            project_list.into_iter().collect()
        } else {
            package_list.into_iter().collect()
        };
        let mut reviewers: BTreeSet<String> = obs_reviewers.clone();
        if let Some(workflow) = workflow {
            // Absent Reviewers is an empty list, as the gate reads
            // it; a present one must be a list or a dict of plain
            // names (a leading `+`, `-`, `*` or `~` is an autogits
            // marker, not part of the name).
            let Some(workflow) = workflow.as_object() else {
                return Ok(unreadable(format!(
                    "{owner}/{repo}'s workflow.config{at} did not parse"
                )));
            };
            let names: Vec<String> = match workflow.get("Reviewers") {
                None => Vec::new(),
                Some(serde_json::Value::Array(items)) => {
                    match items
                        .iter()
                        .map(|item| item.as_str().map(str::to_string))
                        .collect::<Option<Vec<_>>>()
                    {
                        Some(names) => names,
                        None => {
                            return Ok(unreadable(format!(
                                "{owner}/{repo}'s workflow.config{at} did not parse"
                            )));
                        }
                    }
                }
                Some(serde_json::Value::Object(map)) => map.keys().cloned().collect(),
                Some(_) => {
                    return Ok(unreadable(format!(
                        "{owner}/{repo}'s workflow.config{at} did not parse"
                    )));
                }
            };
            for name in &names {
                let stripped = name.trim_start_matches(['+', '-', '*', '~']);
                if !valid_login(stripped) {
                    return Ok(unreadable(format!(
                        "{owner}/{repo}'s workflow.config{at} did not parse"
                    )));
                }
                reviewers.insert(stripped.to_string());
            }
        }
        if !reviewers.is_empty() {
            return Ok(ForwardRole::Blocked {
                reviewers: reviewers.into_iter().collect(),
            });
        }
        // Exact membership: a group entry stays "@<group>", so a
        // group named like the user never qualifies them — the
        // gate tests `user in maints` the same way. The
        // validation loop above still strips '@' — that only
        // checks a group name is itself a valid login.
        let in_maints = maints.contains(self.user);
        if in_maints {
            let scope = if maintainership
                .packages
                .get(self.package)
                .is_some_and(|info| !info.names().is_empty())
            {
                "package"
            } else {
                "project"
            };
            return Ok(ForwardRole::Eligible {
                why: format!("{scope} maintainer in {owner}/{repo}/_maintainership.json{at}"),
            });
        }
        Ok(ForwardRole::NotYours {
            why: format!("not a maintainer in {owner}/{repo}/_maintainership.json{at}"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::Credentials;
    use crate::gitea::GiteaClient;
    use crate::obs::test_support::{basic_credentials, FakeHttp};
    use crate::url::build_url;

    const BASE: &str = "https://api.opensuse.org";
    const PROJECT: &str = "devel:languages:python";
    const PACKAGE: &str = "python-foo";
    const USER: &str = "alice";
    const DEVEL_SRCMD5: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SPEC_MD5: &str = "11111111111111111111111111111111";
    const OTHER_MD5: &str = "22222222222222222222222222222222";

    fn obs_client(http: &FakeHttp) -> ObsClient<'_> {
        ObsClient::with_credentials(http, basic_credentials()).unwrap()
    }

    fn gitea_client(http: &FakeHttp) -> GiteaClient<'_> {
        GiteaClient::with_base(
            http,
            "https://src.opensuse.org",
            Credentials::Bearer {
                token: "test-token".to_string(),
            },
        )
        .unwrap()
    }

    fn search_url(search: &RequestSearch) -> String {
        build_url(
            BASE,
            &["search", "request"],
            &[("match", &search.match_expr().unwrap())],
        )
    }

    fn one_search_url() -> String {
        search_url(
            &RequestSearch::new()
                .creators(vec![USER.to_string()])
                .target_projects(vec![PROJECT.to_string()])
                .target_packages(vec![PACKAGE.to_string()])
                .states(vec![
                    RequestState::New,
                    RequestState::Review,
                    RequestState::Declined,
                    RequestState::Accepted,
                    RequestState::Revoked,
                    RequestState::Superseded,
                ])
                .types(vec!["submit".to_string()]),
        )
    }

    fn forwards_search_url(states: Vec<RequestState>, since: Option<&str>) -> String {
        let mut search = RequestSearch::new()
            .source_projects(vec![PROJECT.to_string()])
            .target_projects(vec![FACTORY_PROJECT.to_string()])
            .target_packages(vec![PACKAGE.to_string()])
            .states(states)
            .types(vec!["submit".to_string()]);
        if let Some(since) = since {
            search = search.since(since.to_string());
        }
        search_url(&search)
    }

    fn open_forwards_url() -> String {
        forwards_search_url(
            vec![
                RequestState::New,
                RequestState::Review,
                RequestState::Declined,
            ],
            None,
        )
    }

    fn mine_search_url(since: &str) -> String {
        search_url(
            &RequestSearch::new()
                .creators(vec![USER.to_string()])
                .states(vec![RequestState::Accepted])
                .types(vec!["submit".to_string()])
                .since(since.to_string()),
        )
    }

    fn directory_url(project: &str, package: &str) -> String {
        format!("{BASE}/public/source/{project}/{package}")
    }

    fn directory_rev_url(project: &str, package: &str, rev: &str) -> String {
        format!("{BASE}/public/source/{project}/{package}?rev={rev}")
    }

    fn package_meta_url(project: &str, package: &str) -> String {
        format!("{BASE}/public/source/{project}/{package}/_meta")
    }

    fn authed_package_meta_url(project: &str, package: &str) -> String {
        format!("{BASE}/source/{project}/{package}/_meta")
    }

    fn project_meta_url(project: &str) -> String {
        format!("{BASE}/public/source/{project}/_meta")
    }

    fn history_url(project: &str, package: &str, limit: Option<u32>) -> String {
        match limit {
            Some(limit) => format!("{BASE}/source/{project}/{package}/_history?limit={limit}"),
            None => format!("{BASE}/source/{project}/{package}/_history"),
        }
    }

    fn deleted_listing_url(project: &str, package: &str) -> String {
        format!("{BASE}/source/{project}/{package}?deleted=1")
    }

    #[allow(clippy::too_many_arguments)]
    fn request_xml(
        id: u64,
        creator: &str,
        state: &str,
        when: &str,
        created: &str,
        who: &str,
        comment: &str,
        source_project: &str,
        source_package: &str,
        source_rev: Option<&str>,
        target_project: &str,
        target_package: &str,
    ) -> String {
        let rev = source_rev.map_or(String::new(), |rev| format!(" rev=\"{rev}\""));
        let comment = if comment.is_empty() {
            String::new()
        } else {
            format!("<comment>{comment}</comment>")
        };
        format!(
            "<request creator=\"{creator}\" id=\"{id}\"><action type=\"submit\"><source package=\"{source_package}\" project=\"{source_project}\"{rev}/><target package=\"{target_package}\" project=\"{target_project}\"/></action><state name=\"{state}\" when=\"{when}\" who=\"{who}\" created=\"{created}\">{comment}</state></request>"
        )
    }

    fn collection(requests: &[String]) -> String {
        format!(
            "<collection matches=\"{}\">{}</collection>",
            requests.len(),
            requests.join("")
        )
    }

    fn directory_xml(srcmd5: &str, entries: &[(&str, &str)]) -> String {
        let mut out = format!(
            "<directory name=\"{PROJECT}/{PACKAGE}\" rev=\"2\" vrev=\"2\" srcmd5=\"{srcmd5}\">"
        );
        for (name, md5) in entries {
            out.push_str(&format!(
                "<entry name=\"{name}\" md5=\"{md5}\" size=\"120\" mtime=\"1700000000\"/>"
            ));
        }
        out.push_str("</directory>");
        out
    }

    fn package_meta_xml(
        project: &str,
        package: &str,
        devel: Option<(&str, &str)>,
        persons: &[(&str, &str)],
        groups: &[(&str, &str)],
        scmsync: Option<&str>,
    ) -> String {
        let mut out = format!("<package name=\"{package}\" project=\"{project}\">");
        if let Some(url) = scmsync {
            out.push_str(&format!("<scmsync>{url}</scmsync>"));
        }
        if let Some((devel_project, devel_package)) = devel {
            out.push_str(&format!(
                "<devel project=\"{devel_project}\" package=\"{devel_package}\"/>"
            ));
        }
        for (name, role) in persons {
            out.push_str(&format!("<person userid=\"{name}\" role=\"{role}\"/>"));
        }
        for (name, role) in groups {
            out.push_str(&format!("<group groupid=\"{name}\" role=\"{role}\"/>"));
        }
        out.push_str("</package>");
        out
    }

    fn project_meta_xml(
        project: &str,
        persons: &[(&str, &str)],
        groups: &[(&str, &str)],
        scmsync: Option<&str>,
    ) -> String {
        let mut out = format!("<project name=\"{project}\">");
        if let Some(url) = scmsync {
            out.push_str(&format!("<scmsync>{url}</scmsync>"));
        }
        for (name, role) in persons {
            out.push_str(&format!("<person userid=\"{name}\" role=\"{role}\"/>"));
        }
        for (name, role) in groups {
            out.push_str(&format!("<group groupid=\"{name}\" role=\"{role}\"/>"));
        }
        out.push_str("</project>");
        out
    }

    fn history_xml(entries: &[(u64, &str, u64, Option<u64>)]) -> String {
        let mut out = String::from("<revisionlist>");
        for (rev, srcmd5, time, request_id) in entries {
            out.push_str(&format!(
                "<revision rev=\"{rev}\" vrev=\"1\"><srcmd5>{srcmd5}</srcmd5><version>1.0</version><time>{time}</time><user>alice</user><comment>x</comment>"
            ));
            if let Some(id) = request_id {
                out.push_str(&format!("<requestid>{id}</requestid>"));
            }
            out.push_str("</revision>");
        }
        out.push_str("</revisionlist>");
        out
    }

    /// The base scenario: no own requests, the devel tree holds one
    /// spec, no forwards, and the user maintains the package. The
    /// Factory reads are added per test: a canned 404 shadows a
    /// body for the same URL in the fake, so the base registers
    /// no Factory 404 that a test would override with a body.
    fn base_http() -> FakeHttp {
        FakeHttp::new()
            .with_get(&one_search_url(), &collection(&[]))
            .with_get(
                &directory_url(PROJECT, PACKAGE),
                &directory_xml(DEVEL_SRCMD5, &[("python-foo.spec", SPEC_MD5)]),
            )
            .with_get(&open_forwards_url(), &collection(&[]))
            .with_get(
                &package_meta_url(PROJECT, PACKAGE),
                &package_meta_xml(PROJECT, PACKAGE, None, &[(USER, "maintainer")], &[], None),
            )
            .with_get(
                &project_meta_url(PROJECT),
                &project_meta_xml(PROJECT, &[], &[], None),
            )
    }

    /// Factory has no meta for the package: the spelling check
    /// lists the project, which holds no match.
    fn factory_meta_absent(http: FakeHttp) -> FakeHttp {
        http.with_get_error(
            &package_meta_url(FACTORY_PROJECT, PACKAGE),
            ErrorKind::NotFound,
        )
        .with_get(
            &format!("{BASE}/public/source/{FACTORY_PROJECT}"),
            &directory_xml(OTHER_MD5, &[("python-bar", SPEC_MD5)]),
        )
    }

    /// Factory has no tree for the package: the listing 404s, and
    /// the hidden probe's authenticated meta 404s with it.
    fn factory_tree_absent(http: FakeHttp) -> FakeHttp {
        http.with_get_error(
            &directory_url(FACTORY_PROJECT, PACKAGE),
            ErrorKind::NotFound,
        )
        .with_get_error(
            &authed_package_meta_url(FACTORY_PROJECT, PACKAGE),
            ErrorKind::NotFound,
        )
    }

    /// Factory never held the package: the include-deleted
    /// listing 404s.
    fn factory_deleted_absent(http: FakeHttp) -> FakeHttp {
        http.with_get_error(
            &deleted_listing_url(FACTORY_PROJECT, PACKAGE),
            ErrorKind::NotFound,
        )
    }

    /// Factory holds the package with other files than the devel
    /// tree's.
    fn factory_tree_present(http: FakeHttp) -> FakeHttp {
        http.with_get(
            &directory_url(FACTORY_PROJECT, PACKAGE),
            &directory_xml(OTHER_MD5, &[("python-foo.spec", OTHER_MD5)]),
        )
    }

    /// The accepted-forwards read with no accepted forwards: the
    /// last-change read (2023-11-14) and the empty search for its
    /// date. A Factory copy that differs reaches this read before
    /// the role step.
    fn no_accepted_forwards(http: FakeHttp) -> FakeHttp {
        http.with_get(
            &history_url(PROJECT, PACKAGE, Some(1)),
            &history_xml(&[(2, DEVEL_SRCMD5, 1700000000, Some(99))]),
        )
        .with_get(
            &forwards_search_url(vec![RequestState::Accepted], Some("2023-11-14")),
            &collection(&[]),
        )
    }

    fn check(http: &FakeHttp) -> ForwardCheckResult {
        let client = obs_client(http);
        client
            .forward_check(PROJECT, PACKAGE, USER, None)
            .expect("forward check decides")
    }

    fn open_forward(id: u64, creator: &str, rev: &str) -> String {
        request_xml(
            id,
            creator,
            "review",
            "2026-11-20T10:00:00",
            "2026-11-20T10:00:00",
            creator,
            "",
            PROJECT,
            PACKAGE,
            Some(rev),
            FACTORY_PROJECT,
            PACKAGE,
        )
    }

    fn declined_forward(id: u64, creator: &str, rev: &str) -> String {
        request_xml(
            id,
            creator,
            "declined",
            "2026-11-20T10:00:00",
            "2026-11-20T10:00:00",
            "carol",
            "not yet",
            PROJECT,
            PACKAGE,
            Some(rev),
            FACTORY_PROJECT,
            PACKAGE,
        )
    }

    #[test]
    fn forward_check_not_landed_for_open_own_request() {
        let http = base_http().with_get(
            &one_search_url(),
            &collection(&[request_xml(
                123,
                USER,
                "new",
                "2026-11-20T10:00:00",
                "2026-11-20T10:00:00",
                USER,
                "",
                PROJECT,
                PACKAGE,
                None,
                PROJECT,
                PACKAGE,
            )]),
        );
        let result = check(&http);
        assert_eq!(result.verdict, ForwardCheckVerdict::NotLanded);
        assert_eq!(result.detail, "123 new");
        assert_eq!(result.request_id, Some(123));
    }

    #[test]
    fn forward_check_devel_declined_carries_the_reason() {
        let http = base_http().with_get(
            &one_search_url(),
            &collection(&[request_xml(
                124,
                USER,
                "declined",
                "2026-11-20T10:00:00",
                "2026-11-20T10:00:00",
                "bob",
                "needs a changelog entry",
                PROJECT,
                PACKAGE,
                None,
                PROJECT,
                PACKAGE,
            )]),
        );
        let result = check(&http);
        assert_eq!(result.verdict, ForwardCheckVerdict::DevelDeclined);
        assert_eq!(result.detail, "124 by bob: needs a changelog entry");
        assert_eq!(result.request_id, Some(124));
    }

    #[test]
    fn forward_check_gone_when_the_devel_tree_is_absent() {
        // The hidden probe reads the authenticated meta route:
        // it must 404 too, or the package reads as hidden.
        let http = factory_meta_absent(base_http())
            .with_get_error(&directory_url(PROJECT, PACKAGE), ErrorKind::NotFound)
            .with_get_error(
                &authed_package_meta_url(PROJECT, PACKAGE),
                ErrorKind::NotFound,
            );
        let client = obs_client(&http);
        let result = client
            .forward_check(PROJECT, PACKAGE, USER, None)
            .expect("forward check decides");
        assert_eq!(result.verdict, ForwardCheckVerdict::Gone);
        assert_eq!(result.detail, format!("no longer in {PROJECT}"));
    }

    #[test]
    fn forward_check_hidden_package_fails_closed_not_gone() {
        // The listing 404s, but the authenticated meta answers:
        // the package is hidden, not gone, so the check errors
        // instead of calling it GONE.
        let http = factory_meta_absent(base_http())
            .with_get_error(&directory_url(PROJECT, PACKAGE), ErrorKind::NotFound)
            .with_get(
                &authed_package_meta_url(PROJECT, PACKAGE),
                &package_meta_xml(PROJECT, PACKAGE, None, &[(USER, "maintainer")], &[], None),
            );
        let client = obs_client(&http);
        let err = client
            .forward_check(PROJECT, PACKAGE, USER, None)
            .expect_err("a hidden package fails closed");
        assert_eq!(err.kind(), ErrorKind::ServerError);
    }

    #[test]
    fn forward_check_mine_open_current() {
        let http = factory_meta_absent(base_http()).with_get(
            &open_forwards_url(),
            &collection(&[open_forward(1001, USER, DEVEL_SRCMD5)]),
        );
        let result = check(&http);
        assert_eq!(result.verdict, ForwardCheckVerdict::MineOpen);
        assert_eq!(result.detail, "1001 review current");
        assert_eq!(result.request_id, Some(1001));
        assert_eq!(result.current, Some(true));
    }

    #[test]
    fn forward_check_forwarded_stale_by_files() {
        let http = factory_meta_absent(base_http())
            .with_get(
                &open_forwards_url(),
                &collection(&[open_forward(1002, "bob", OTHER_MD5)]),
            )
            .with_get(
                &directory_rev_url(PROJECT, PACKAGE, OTHER_MD5),
                &directory_xml(OTHER_MD5, &[("python-foo.spec", OTHER_MD5)]),
            );
        let result = check(&http);
        assert_eq!(result.verdict, ForwardCheckVerdict::Forwarded);
        assert_eq!(result.detail, "1002 by bob review stale");
        assert_eq!(result.request_id, Some(1002));
        assert_eq!(result.current, Some(false));
    }

    #[test]
    fn forward_check_in_factory_when_files_match() {
        let http = factory_meta_absent(base_http()).with_get(
            &directory_url(FACTORY_PROJECT, PACKAGE),
            &directory_xml(OTHER_MD5, &[("python-foo.spec", SPEC_MD5)]),
        );
        let result = check(&http);
        assert_eq!(result.verdict, ForwardCheckVerdict::InFactory);
        assert_eq!(result.detail, "");
    }

    #[test]
    fn forward_check_due_when_factory_holds_other_files() {
        let http = no_accepted_forwards(factory_tree_present(factory_meta_absent(base_http())));
        let result = check(&http);
        assert_eq!(result.verdict, ForwardCheckVerdict::Due);
        assert_eq!(result.detail, "");
    }

    #[test]
    fn forward_check_new_in_factory_when_factory_never_held_it() {
        let http = factory_deleted_absent(factory_tree_absent(factory_meta_absent(base_http())));
        let result = check(&http);
        assert_eq!(result.verdict, ForwardCheckVerdict::NewInFactory);
        assert_eq!(result.detail, "ask before submitting a new package");
    }

    #[test]
    fn forward_check_new_in_factory_deleted_names_the_deletion() {
        let http = factory_tree_absent(factory_meta_absent(base_http())).with_get(
            &deleted_listing_url(FACTORY_PROJECT, PACKAGE),
            &directory_xml(OTHER_MD5, &[("python-foo.spec", SPEC_MD5)]),
        );
        let result = check(&http);
        assert_eq!(result.verdict, ForwardCheckVerdict::NewInFactory);
        assert_eq!(
            result.detail,
            "deleted from openSUSE:Factory: ask before submitting it again"
        );
    }

    #[test]
    fn forward_check_maintainers_when_a_reviewer_is_set() {
        let http = no_accepted_forwards(factory_tree_present(factory_meta_absent(base_http())))
            .with_get(
                &project_meta_url(PROJECT),
                &project_meta_xml(PROJECT, &[("carol", "reviewer")], &[], None),
            );
        let result = check(&http);
        assert_eq!(result.verdict, ForwardCheckVerdict::Maintainers);
        assert_eq!(result.detail, "reviewer role set");
    }

    #[test]
    fn forward_check_maintainers_when_someone_else_maintains_it() {
        let http = no_accepted_forwards(factory_tree_present(factory_meta_absent(base_http())))
            .with_get(
                &package_meta_url(PROJECT, PACKAGE),
                &package_meta_xml(PROJECT, PACKAGE, None, &[("bob", "maintainer")], &[], None),
            );
        let result = check(&http);
        assert_eq!(result.verdict, ForwardCheckVerdict::Maintainers);
        assert_eq!(result.detail, "");
    }

    #[test]
    fn forward_check_wrong_devel_when_factory_develops_elsewhere() {
        // The decision stops at the Factory devel record: only
        // the own-request search and the Factory meta are read.
        let http = FakeHttp::new()
            .with_get(&one_search_url(), &collection(&[]))
            .with_get(
                &package_meta_url(FACTORY_PROJECT, PACKAGE),
                &package_meta_xml(
                    FACTORY_PROJECT,
                    PACKAGE,
                    Some(("devel:other", PACKAGE)),
                    &[],
                    &[],
                    None,
                ),
            )
            .with_get_error(&directory_url("devel:other", PACKAGE), ErrorKind::NotFound);
        let result = check(&http);
        assert_eq!(result.verdict, ForwardCheckVerdict::WrongDevel);
        assert_eq!(result.detail, "openSUSE:Factory develops it in devel:other");
    }

    #[test]
    fn forward_check_wrong_devel_when_a_link_points_back_is_not_wrong() {
        // Factory's devel project links back to this package: the
        // forward is still this project's to file.
        let http = factory_deleted_absent(factory_tree_absent(base_http())).with_get(
            &package_meta_url(FACTORY_PROJECT, PACKAGE),
            &package_meta_xml(
                FACTORY_PROJECT,
                PACKAGE,
                Some(("devel:other", PACKAGE)),
                &[],
                &[],
                None,
            ),
        );
        let http = http.with_get(
            &directory_url("devel:other", PACKAGE),
            &format!(
                "<directory name=\"devel:other/{PACKAGE}\" rev=\"1\" vrev=\"1\" srcmd5=\"{OTHER_MD5}\"><linkinfo project=\"{PROJECT}\" package=\"{PACKAGE}\" srcmd5=\"{OTHER_MD5}\" xsrcmd5=\"{OTHER_MD5}\"/></directory>"
            ),
        );
        let result = check(&http);
        assert_eq!(result.verdict, ForwardCheckVerdict::NewInFactory);
    }

    #[test]
    fn forward_check_wrong_devel_under_another_spelling() {
        // The package under check is python-authlib, not
        // python-foo: its own scenario, not the base one. Factory
        // has no python-authlib meta, but lists python-Authlib.
        let one_url = search_url(
            &RequestSearch::new()
                .creators(vec![USER.to_string()])
                .target_projects(vec![PROJECT.to_string()])
                .target_packages(vec!["python-authlib".to_string()])
                .states(vec![
                    RequestState::New,
                    RequestState::Review,
                    RequestState::Declined,
                    RequestState::Accepted,
                    RequestState::Revoked,
                    RequestState::Superseded,
                ])
                .types(vec!["submit".to_string()]),
        );
        let http = FakeHttp::new()
            .with_get(&one_url, &collection(&[]))
            .with_get_error(
                &package_meta_url(FACTORY_PROJECT, "python-authlib"),
                ErrorKind::NotFound,
            )
            .with_get(
                &format!("{BASE}/public/source/{FACTORY_PROJECT}"),
                &directory_xml(OTHER_MD5, &[("python-Authlib", SPEC_MD5)]),
            );
        let client = obs_client(&http);
        let result = client
            .forward_check(PROJECT, "python-authlib", USER, None)
            .expect("forward check decides");
        assert_eq!(result.verdict, ForwardCheckVerdict::WrongDevel);
        assert!(result
            .detail
            .starts_with("NOT IN openSUSE:Factory as python-authlib, but it has python-Authlib"));
    }

    #[test]
    fn forward_check_declined_current_by_someone_else() {
        let http = factory_tree_absent(factory_meta_absent(base_http())).with_get(
            &open_forwards_url(),
            &collection(&[request_xml(
                1003,
                "bob",
                "declined",
                "2026-11-20T10:00:00",
                "2026-11-20T10:00:00",
                "carol",
                "breaks the build",
                PROJECT,
                PACKAGE,
                Some(DEVEL_SRCMD5),
                FACTORY_PROJECT,
                PACKAGE,
            )]),
        );
        let result = check(&http);
        assert_eq!(result.verdict, ForwardCheckVerdict::Declined);
        assert_eq!(result.detail, "1003 by carol: breaks the build");
        assert_eq!(result.current, Some(true));
    }

    #[test]
    fn forward_check_mine_declined_current() {
        let http = factory_tree_absent(factory_meta_absent(base_http())).with_get(
            &open_forwards_url(),
            &collection(&[request_xml(
                1004,
                USER,
                "declined",
                "2026-11-20T10:00:00",
                "2026-11-20T10:00:00",
                "carol",
                "fix the spec first",
                PROJECT,
                PACKAGE,
                Some(DEVEL_SRCMD5),
                FACTORY_PROJECT,
                PACKAGE,
            )]),
        );
        let result = check(&http);
        assert_eq!(result.verdict, ForwardCheckVerdict::MineDeclined);
        assert_eq!(result.detail, "1004 by carol: fix the spec first");
    }

    #[test]
    fn forward_check_foreign_declined_when_an_older_one_is_theirs() {
        let http = no_accepted_forwards(factory_tree_present(factory_meta_absent(base_http())))
            .with_get(
                &open_forwards_url(),
                &collection(&[declined_forward(1005, "bob", OTHER_MD5)]),
            )
            .with_get(
                &directory_rev_url(PROJECT, PACKAGE, OTHER_MD5),
                &directory_xml(OTHER_MD5, &[("python-foo.spec", OTHER_MD5)]),
            );
        let result = check(&http);
        assert_eq!(result.verdict, ForwardCheckVerdict::ForeignDeclined);
        assert_eq!(result.detail, "1005 by carol: not yet");
        assert_eq!(result.current, Some(false));
    }

    #[test]
    fn forward_check_due_notes_the_supersede_for_an_older_own_decline() {
        let http = no_accepted_forwards(factory_tree_present(factory_meta_absent(base_http())))
            .with_get(
                &open_forwards_url(),
                &collection(&[declined_forward(1006, USER, OTHER_MD5)]),
            )
            .with_get(
                &directory_rev_url(PROJECT, PACKAGE, OTHER_MD5),
                &directory_xml(OTHER_MD5, &[("python-foo.spec", OTHER_MD5)]),
            );
        let result = check(&http);
        assert_eq!(result.verdict, ForwardCheckVerdict::Due);
        assert_eq!(result.detail, "supersede 1006 with --supersede");
    }

    #[test]
    fn forward_check_due_created_by_your_request() {
        // The package was created by your accepted request and
        // Factory never held it: DUE, with the note that
        // distinguishes it from NEW-IN-FACTORY.
        let http = factory_deleted_absent(factory_tree_absent(factory_meta_absent(base_http())))
            .with_get(
                &one_search_url(),
                &collection(&[request_xml(
                    99,
                    USER,
                    "accepted",
                    "2023-11-14T10:00:00",
                    "2023-11-14T09:00:00",
                    USER,
                    "",
                    "home:alice",
                    PACKAGE,
                    None,
                    PROJECT,
                    PACKAGE,
                )]),
            )
            .with_get(
                &history_url(PROJECT, PACKAGE, None),
                &history_xml(&[(2, DEVEL_SRCMD5, 1700000000, Some(99))]),
            );
        let result = check(&http);
        assert_eq!(result.verdict, ForwardCheckVerdict::Due);
        assert_eq!(result.detail, "NEW-IN-FACTORY, created by your request");
    }

    #[test]
    fn forward_check_due_created_by_your_request_notes_the_supersede() {
        // The same, with an older own decline to supersede: both
        // notes join with "; ".
        let http = factory_deleted_absent(factory_tree_absent(factory_meta_absent(base_http())))
            .with_get(
                &one_search_url(),
                &collection(&[request_xml(
                    99,
                    USER,
                    "accepted",
                    "2023-11-14T10:00:00",
                    "2023-11-14T09:00:00",
                    USER,
                    "",
                    "home:alice",
                    PACKAGE,
                    None,
                    PROJECT,
                    PACKAGE,
                )]),
            )
            .with_get(
                &history_url(PROJECT, PACKAGE, None),
                &history_xml(&[(2, DEVEL_SRCMD5, 1700000000, Some(99))]),
            )
            .with_get(
                &open_forwards_url(),
                &collection(&[declined_forward(1006, USER, OTHER_MD5)]),
            )
            .with_get(
                &directory_rev_url(PROJECT, PACKAGE, OTHER_MD5),
                &directory_xml(OTHER_MD5, &[("python-foo.spec", OTHER_MD5)]),
            );
        let result = check(&http);
        assert_eq!(result.verdict, ForwardCheckVerdict::Due);
        assert_eq!(
            result.detail,
            "NEW-IN-FACTORY, created by your request; supersede 1006 with --supersede"
        );
    }

    #[test]
    fn forward_check_accepted_forward_current_since_the_last_change() {
        // 1700000000 is 2023-11-14 UTC.
        let http = factory_tree_present(factory_meta_absent(base_http()))
            .with_get(
                &history_url(PROJECT, PACKAGE, Some(1)),
                &history_xml(&[(2, DEVEL_SRCMD5, 1700000000, Some(99))]),
            )
            .with_get(
                &forwards_search_url(vec![RequestState::Accepted], Some("2023-11-14")),
                &collection(&[request_xml(
                    1007,
                    "bob",
                    "accepted",
                    "2023-11-15T10:00:00",
                    "2023-11-15T10:00:00",
                    "bob",
                    "",
                    PROJECT,
                    PACKAGE,
                    Some(DEVEL_SRCMD5),
                    FACTORY_PROJECT,
                    PACKAGE,
                )]),
            );
        let result = check(&http);
        assert_eq!(result.verdict, ForwardCheckVerdict::Forwarded);
        assert_eq!(result.detail, "1007 by bob accepted current");
        assert_eq!(result.current, Some(true));
    }

    #[test]
    fn forward_check_out_of_range_history_time_fails_closed() {
        // 253402300800 is one second past year 9999: the server
        // timestamp is out of the `time` calendar's range, so the
        // check fails closed instead of reading forwards since
        // the saturated epoch date. No forwards-search mock is
        // registered: last_change() fails before any search runs.
        let http = factory_tree_present(factory_meta_absent(base_http())).with_get(
            &history_url(PROJECT, PACKAGE, Some(1)),
            &history_xml(&[(2, DEVEL_SRCMD5, 253402300800, Some(99))]),
        );
        let client = obs_client(&http);
        let err = client
            .forward_check(PROJECT, PACKAGE, USER, None)
            .expect_err("out-of-range history time fails closed");
        assert_eq!(err.kind(), ErrorKind::ServerError);
    }

    #[test]
    fn forward_check_link_expansion_compares_expanded_files() {
        // The forward's revision is not the devel srcmd5, so
        // `carries` reads the devel package at that revision and
        // compares files: both listings are the same `_link`, and
        // the expansion — the link target's files — is what
        // matches, not the link itself.
        let link_listing = format!(
            "<directory name=\"{PROJECT}/{PACKAGE}\" rev=\"2\" vrev=\"2\" srcmd5=\"{DEVEL_SRCMD5}\"><entry name=\"_link\" md5=\"{SPEC_MD5}\" size=\"120\" mtime=\"1700000000\"/></directory>"
        );
        let http = factory_meta_absent(base_http())
            .with_get(&directory_url(PROJECT, PACKAGE), &link_listing)
            .with_get(
                &directory_rev_url(PROJECT, PACKAGE, OTHER_MD5),
                &link_listing,
            )
            .with_get(
                &format!("{BASE}/public/source/{PROJECT}/{PACKAGE}/_link"),
                &format!(
                    "<link project=\"devel:languages:python\" package=\"python-foo-base\" rev=\"{OTHER_MD5}\"/>"
                ),
            )
            .with_get(
                &directory_rev_url("devel:languages:python", "python-foo-base", OTHER_MD5),
                &directory_xml(OTHER_MD5, &[("python-foo.spec", SPEC_MD5)]),
            )
            .with_get(
                &open_forwards_url(),
                &collection(&[open_forward(1008, "bob", OTHER_MD5)]),
            );
        let result = check(&http);
        assert_eq!(result.verdict, ForwardCheckVerdict::Forwarded);
        assert_eq!(result.detail, "1008 by bob review current");
    }

    #[test]
    fn forward_check_git_role_eligible_from_the_project_git() {
        let http = no_accepted_forwards(factory_tree_present(factory_meta_absent(
            base_http(),
        )))
            .with_get(
                &project_meta_url(PROJECT),
                &project_meta_xml(
                    PROJECT,
                    &[],
                    &[],
                    Some("https://src.opensuse.org/openSUSE/factory#factory"),
                ),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/factory/raw/_maintainership.json?ref=factory",
                "{\"header\": {\"document\": \"obs-maintainers\", \"version\": \"1.0\"}, \"project\": {\"users\": [\"carol\"], \"groups\": []}, \"packages\": {\"python-foo\": {\"users\": [\"alice\"], \"groups\": []}}}",
            )
            .with_get_error(
                "https://src.opensuse.org/api/v1/repos/openSUSE/factory/raw/workflow.config?ref=factory",
                ErrorKind::NotFound,
            );
        let client = obs_client(&http);
        let gitea = gitea_client(&http);
        let result = client
            .forward_check(PROJECT, PACKAGE, USER, Some(&gitea))
            .expect("forward check decides");
        assert_eq!(result.verdict, ForwardCheckVerdict::Due);
    }

    #[test]
    fn forward_check_git_role_blocked_by_workflow_reviewers() {
        let http = no_accepted_forwards(factory_tree_present(factory_meta_absent(
            base_http(),
        )))
            .with_get(
                &project_meta_url(PROJECT),
                &project_meta_xml(
                    PROJECT,
                    &[],
                    &[],
                    Some("https://src.opensuse.org/openSUSE/factory#factory"),
                ),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/factory/raw/_maintainership.json?ref=factory",
                "{\"header\": {\"document\": \"obs-maintainers\", \"version\": \"1.0\"}, \"project\": {\"users\": [\"carol\"], \"groups\": []}, \"packages\": {\"python-foo\": {\"users\": [\"alice\"], \"groups\": []}}}",
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/factory/raw/workflow.config?ref=factory",
                "// reviewers\n{\"Reviewers\": [\"+carol\"]}",
            );
        let client = obs_client(&http);
        let gitea = gitea_client(&http);
        let result = client
            .forward_check(PROJECT, PACKAGE, USER, Some(&gitea))
            .expect("forward check decides");
        assert_eq!(result.verdict, ForwardCheckVerdict::Maintainers);
        assert_eq!(result.detail, "reviewer role set");
    }

    #[test]
    fn forward_check_git_role_unreadable_without_maintainership() {
        let http = no_accepted_forwards(factory_tree_present(factory_meta_absent(
            base_http(),
        )))
            .with_get(
                &project_meta_url(PROJECT),
                &project_meta_xml(
                    PROJECT,
                    &[],
                    &[],
                    Some("https://src.opensuse.org/openSUSE/factory#factory"),
                ),
            )
            .with_get_error(
                "https://src.opensuse.org/api/v1/repos/openSUSE/factory/raw/_maintainership.json?ref=factory",
                ErrorKind::NotFound,
            );
        let client = obs_client(&http);
        let gitea = gitea_client(&http);
        let result = client
            .forward_check(PROJECT, PACKAGE, USER, Some(&gitea))
            .expect("forward check decides");
        assert_eq!(result.verdict, ForwardCheckVerdict::Unknown);
        assert!(result.detail.contains("has no _maintainership.json"));
    }

    #[test]
    fn forward_check_mine_lists_accepted_targets() {
        let http = FakeHttp::new().with_get(
            &mine_search_url("2026-11-16"),
            &collection(&[
                request_xml(
                    2001,
                    USER,
                    "accepted",
                    "2026-11-20T10:00:00",
                    "2026-11-20T10:00:00",
                    USER,
                    "",
                    "devel:languages:python",
                    "python-foo",
                    None,
                    "devel:languages:python",
                    "python-foo",
                ),
                request_xml(
                    2002,
                    USER,
                    "accepted",
                    "2026-11-20T10:00:00",
                    "2026-11-20T10:00:00",
                    USER,
                    "",
                    "home:alice:branches:devel:languages:python",
                    "python-bar",
                    None,
                    "devel:languages:python",
                    "python-bar",
                ),
                // Before the cut-off: the state change is too old.
                request_xml(
                    2003,
                    USER,
                    "accepted",
                    "2026-11-10T10:00:00",
                    "2026-11-10T10:00:00",
                    USER,
                    "",
                    "devel:other",
                    "other-pkg",
                    None,
                    "devel:other",
                    "other-pkg",
                ),
                // A Factory target is not a devel landing.
                request_xml(
                    2004,
                    USER,
                    "accepted",
                    "2026-11-20T10:00:00",
                    "2026-11-20T10:00:00",
                    USER,
                    "",
                    "devel:languages:python",
                    "python-foo",
                    None,
                    "openSUSE:Factory",
                    "python-foo",
                ),
                // A home target is not a devel landing either.
                request_xml(
                    2005,
                    USER,
                    "accepted",
                    "2026-11-20T10:00:00",
                    "2026-11-20T10:00:00",
                    USER,
                    "",
                    "devel:languages:python",
                    "python-foo",
                    None,
                    "home:alice",
                    "python-foo",
                ),
            ]),
        );
        let client = obs_client(&http);
        let found = client
            .forward_check_mine(USER, "2026-11-16")
            .expect("mine lists");
        assert_eq!(
            found,
            vec![
                (
                    "devel:languages:python".to_string(),
                    "python-bar".to_string()
                ),
                (
                    "devel:languages:python".to_string(),
                    "python-foo".to_string()
                ),
            ]
        );
    }

    #[test]
    fn spelling_key_collapses_flavours_and_separators() {
        assert_eq!(spelling_key("python-Authlib"), "python-authlib");
        assert_eq!(spelling_key("python3-authlib"), "python-authlib");
        assert_eq!(spelling_key("python310-foo"), "python-foo");
        assert_eq!(spelling_key("python3.11-foo"), "python-foo");
        assert_eq!(spelling_key("python3foo"), "python3foo");
        assert_eq!(spelling_key("python3.foo"), "python-foo");
        assert_eq!(spelling_key("python3.11foo"), "python-11foo");
        assert_eq!(spelling_key("python311foo"), "python311foo");
        assert_eq!(spelling_key("foo_bar.baz"), "foo-bar-baz");
        assert_eq!(spelling_key("FOO--BAR"), "foo-bar");
    }

    #[test]
    fn clean_text_collapses_whitespace_and_truncates() {
        assert_eq!(clean_text("  a\n b\t c  ", None), "a b c");
        assert_eq!(clean_text("abcdefghij", Some(5)), "abcd\u{2026}");
        assert_eq!(clean_text("abc", Some(5)), "abc");
    }

    #[test]
    fn clean_text_strips_escape_and_smuggling_characters() {
        // An ANSI colour sequence, an OSC 8 hyperlink, a bidi
        // override, a zero-width joiner and a Tags-block character
        // all vanish; non-ASCII text survives.
        assert_eq!(clean_text("\x1b[31mred\x1b[0m", None), "red");
        assert_eq!(
            clean_text(
                "a\x1b]8;;https://example.invalid\x07link\x1b]8;;\x07 b",
                None
            ),
            "alink b"
        );
        assert_eq!(clean_text("a\u{202e}b\u{200b}c", None), "abc");
        assert_eq!(clean_text("a\u{e0001}b", None), "ab");
        assert_eq!(clean_text("a\rb", None), "ab");
        // A colon sub-parameter SGR sequence strips whole, in
        // both the ESC and the C1 form.
        assert_eq!(clean_text("\x1b[38:5:1mred\x1b[0m", None), "red");
        assert_eq!(clean_text("a\u{9b}38:5:1mb", None), "ab");
        // A sequence that fails leaves its bytes behind: an
        // unterminated CSI, an OSC broken by a stray ESC, a C1
        // OSC that runs to the end of the text, and an ESC before
        // a newline.
        assert_eq!(clean_text("A\x1b[31", None), "A31");
        assert_eq!(clean_text("A\x1b[31\nB", None), "A31 B");
        assert_eq!(clean_text("X\x1b]payload\x1bYrest", None), "Xpayloadrest");
        assert_eq!(clean_text("X\u{9d}payload\x1b\\more", None), "X");
        assert_eq!(clean_text("a\x1b\nb", None), "a b");
        // An OSC that reaches the end of the line is terminated
        // there: its payload goes, the newline survives.
        assert_eq!(clean_text("X\x1b]payload\nmore", None), "X more");
        assert_eq!(
            clean_text("Tom\u{00e1}\u{0161} \u{202e}Chv\u{00e1}tal", None),
            "Tom\u{00e1}\u{0161} Chv\u{00e1}tal"
        );
        // A lone ESC eats one character; a C1 CSI the same way.
        assert_eq!(clean_text("a\x1bb", None), "a");
        assert_eq!(clean_text("a\u{9b}31mb", None), "ab");
    }

    #[test]
    fn valid_ymd_date_accepts_real_dates_only() {
        assert!(valid_ymd_date("2026-11-16"));
        assert!(valid_ymd_date("2024-02-29"));
        assert!(!valid_ymd_date("2026-02-29"));
        assert!(!valid_ymd_date("2026-13-01"));
        assert!(!valid_ymd_date("2026-11-32"));
        assert!(!valid_ymd_date("2026-11-1"));
        assert!(!valid_ymd_date("16-11-2026"));
    }

    #[test]
    fn ymd_from_unix_matches_known_dates() {
        assert_eq!(ymd_from_unix(1700000000), Some("2023-11-14".to_string()));
        assert_eq!(ymd_from_unix(0), Some("1970-01-01".to_string()));
        // The last representable instant, 9999-12-31T23:59:59Z.
        assert_eq!(ymd_from_unix(253402300799), Some("9999-12-31".to_string()));
        // One second past year 9999 is out of range, not the epoch.
        assert_eq!(ymd_from_unix(253402300800), None);
    }

    #[test]
    fn ymd_days_ago_saturates_on_huge_days() {
        // A huge `days` saturates instead of wrapping: the
        // multiplication clamps, the subtraction clamps, and
        // the date is the epoch.
        assert_eq!(ymd_days_ago(u64::MAX), "1970-01-01");
    }

    #[test]
    fn parse_link_tag_reads_project_package_and_rev() {
        assert_eq!(
            parse_link_tag("<link project=\"a:b\" package=\"foo\" rev=\"123\"/>"),
            Some((
                "a:b".to_string(),
                "foo".to_string(),
                Some("123".to_string())
            ))
        );
        assert_eq!(
            parse_link_tag("<?xml version=\"1.0\"?>\n<link package=\"foo\" project=\"a:b\"/>"),
            Some(("a:b".to_string(), "foo".to_string(), None))
        );
        assert_eq!(parse_link_tag("<package/>"), None);
        assert_eq!(parse_link_tag("<link package=\"foo\"/>"), None);
        // A `<linkage>` element before the real `<link>` still
        // resolves, and a lone `<linkage>` is not a link.
        assert_eq!(
            parse_link_tag("<linkage foo=\"bar\"/><link project=\"a:b\" package=\"foo\"/>"),
            Some(("a:b".to_string(), "foo".to_string(), None))
        );
        assert_eq!(parse_link_tag("<linkage foo=\"bar\"/>"), None);
    }

    #[test]
    fn parse_json_with_comments_strips_comments_and_commas() {
        let value = parse_json_with_comments(
            "// a reviewer\n{\"Reviewers\": [\"alice\", /* trailing */ \"bob\",],}",
        )
        .expect("comments parse");
        assert_eq!(value["Reviewers"], serde_json::json!(["alice", "bob"]));
        assert!(parse_json_with_comments("{\"a\": 1,").is_err());
        assert!(parse_json_with_comments("{\"a\": /* never closed").is_err());
    }
}
