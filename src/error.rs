//! The centralized error store.
//!
//! Every error geectl can produce is defined here, in one place, with a
//! stable code, a human message, a remediation, and an exit code. There is
//! exactly one exit path (the binary maps the error kind to its exit code);
//! no code anywhere else invents an exit code or a free-text error identity.
//!
//! The store exists so an agent can distinguish programmatically between
//! not-found, auth-failed, server-error, and invalid-input — the same
//! distinction the exit code and the JSON payload both carry. The error
//! path itself is tested: every kind must render to JSON and to Display
//! without panicking.

use serde::{Deserialize, Serialize};
use std::fmt;

/// The kinds of error geectl can produce. One variant per failure mode;
/// new failure modes get a new variant here, never a free-text string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// The requested resource does not exist (OBS project/package/request).
    NotFound,
    /// Authentication failed (bad credentials, expired token, 401/403).
    AuthFailed,
    /// The server returned an error (5xx, or a 4xx that is the server's
    /// fault, not the caller's).
    ServerError,
    /// The server redirected the request (3xx) and automatic
    /// redirects are disabled: a distinct, actionable state — the
    /// resource moved, so the caller resolves it another way (a
    /// renamed repo, resolved by listing) or requests the redirect
    /// target directly — not a server error.
    Redirect,
    /// The server refused a search because the result exceeds its
    /// configured limit (HTTP 403 with a result-limit body). A
    /// distinct, actionable state: the caller narrows the search,
    /// not an auth failure — the credentials are fine.
    ResultLimitExceeded,
    /// A search matches more results than the bounded read allows
    /// (the OBS paged re-read past its page cap, or the global
    /// Gitea search past its read-back cap). A distinct, actionable
    /// state: the caller narrows the search, like the server's
    /// result limit — the credentials are fine.
    SearchTooBroad,
    /// The caller's input is invalid (bad package/project name, bad flag).
    InvalidInput,
    /// A flag the target backend does not support: a per-arm flag
    /// passed to the other arm (an OBS-only flag on a Gitea ref, or
    /// the reverse). A distinct, actionable state: the flag names
    /// the backend it belongs to, so the caller drops it or scopes
    /// the call to that backend — not a malformed value, which
    /// stays `InvalidInput`.
    UnsupportedFlagForBackend,
    /// A resource with that name already exists (a fork, a repo). A
    /// distinct, actionable state: reuse the existing resource, or
    /// pick another name — not an invalid input and not a server
    /// error.
    AlreadyExists,
    /// A request exceeded its bounded timeout.
    Timeout,
    /// A network error that is not a timeout (DNS, connection refused).
    NetworkError,
    /// TLS verification failed. There is no option to disable verification.
    TlsError,
    /// The configuration is invalid or a required secret is missing.
    ConfigError,
    /// An internal error (a bug). The last resort, never the default.
    InternalError,
    /// A local build failed (non-zero engine exit).
    BuildFailed,
    /// A local build exceeded its bounded timeout.
    BuildTimeout,
    /// A build of the same package is already running.
    BuildInProgress,
    /// The build pulls dependencies from a foreign `home:` project.
    UntrustedProject,
    /// The package is multibuild and no flavor was given.
    MultibuildFlavorRequired,
    /// The requested architecture is not the host architecture.
    UnsupportedArch,
    /// The requested operation has no implementation on the host
    /// operating system (no periodic schedule ships there).
    UnsupportedOs,
    /// The build image could not be pulled or resolved.
    ImageUnavailable,
    /// The container runtime could not apply the cgroup limits:
    /// the memory controller is not delegated to this cgroup tree.
    CgroupUnavailable,
    /// A cached package failed its hdrmd5 check after re-download.
    CacheCorrupt,
    /// A destructive operation was refused: the build root is in use.
    BuildRootInUse,
    /// The directory is not a geectl build root (no marker file).
    NotAGeectlBuildRoot,
    /// A source service run failed (a service binary exited
    /// non-zero, or its package install failed).
    ServiceFailed,
    /// A `spec-cleaner` run failed (its package install failed, or
    /// the binary exited non-zero). Distinct from
    /// [`ErrorKind::ServiceFailed`]: the fix is in the spec or the
    /// spec-cleaner inputs, not in a source service.
    SpecCleanerFailed,
    /// `pre_checkin.sh` failed in the precommit gate. Distinct
    /// from [`ErrorKind::ServiceFailed`]: the fix is in the script,
    /// not in a source service.
    PrecheckinFailed,
    /// `pre_checkin.sh` is not idempotent: it exited zero twice,
    /// but the second run changed files in the source directory.
    /// Distinct from [`ErrorKind::PrecheckinFailed`]: the script
    /// did not fail — it generated something different the second
    /// time, so a generated file was hand-edited or the script
    /// generates non-deterministically.
    PrecheckinNotIdempotent,
    /// A `.changes` validation failed (one or more V-rules), or a
    /// generation was refused (an incomplete draft must not be
    /// written). The context names the findings.
    ValidationFailed,
    /// The directory is not a geectl working copy (no recorded
    /// checkout).
    WorkingCopyNotFound,
    /// The checkout's base revision is behind the server's latest
    /// revision at commit time.
    WorkingCopyOutdated,
    /// The checkout is not in a usable state, or its recorded base
    /// coordinates disagree with its base commit.
    WorkingCopyInconsistent,
    /// The project meta changed while it was being edited, and kept
    /// changing across every retry — the edit was not applied, so no
    /// concurrent change was overwritten.
    ProjectMetaChanged,
    /// A pre-push sanity check failed (a hook, a pushed commit,
    /// or a submodule pointer). The context names the failing
    /// check.
    PrePushCheckFailed,
    /// A merge conflict is left in the working tree.
    FileConflict,
    /// A commit was requested with nothing to commit.
    NothingToCommit,
    /// Files the commit was sending changed while the commit was
    /// running (edited in the worktree, or re-staged). The context
    /// names the files.
    CommitInputsChanged,
    /// The git binary is not on PATH. The working copy operates
    /// through git; without the binary there is no checkout.
    NoGit,
    /// The project has more repositories than the operation supports.
    /// prjconf validate/clean evaluate one buildconfig per
    /// repository and refuse past the bound instead of spinning
    /// unboundedly. The context names the count and the bound.
    TooManyRepositories,
    /// A write into a maintained product was refused: the target
    /// project is a released product (`*:Update`) or a maintenance
    /// project (`openSUSE:Maintenance`, or an incident project `openSUSE:Maintenance:<id>`). The context names the
    /// refused target and the operation.
    MaintainedProductWrite,
    /// Filing into a scmsync-fed target was refused: the target
    /// project's meta carries `<scmsync>`, so the project syncs
    /// from git and takes no submit requests. The context names
    /// the refused target.
    ScmsyncFedTarget,
    /// A write into a devel project was refused while the opt-in
    /// guard is on (`GEECTL_GUARD_DEVEL_WRITES=1`): the target
    /// project is the devel project of the package being written,
    /// and it is not a home project. The context names the refused
    /// target, the package, and the operation.
    DevelProjectWrite,
}

impl ErrorKind {
    /// Stable machine-readable code for this kind.
    pub fn code(self) -> &'static str {
        match self {
            ErrorKind::NotFound => "not_found",
            ErrorKind::AuthFailed => "auth_failed",
            ErrorKind::ServerError => "server_error",
            ErrorKind::Redirect => "redirect",
            ErrorKind::ResultLimitExceeded => "result_limit_exceeded",
            ErrorKind::SearchTooBroad => "search_too_broad",
            ErrorKind::InvalidInput => "invalid_input",
            ErrorKind::UnsupportedFlagForBackend => "unsupported_flag_for_backend",
            ErrorKind::AlreadyExists => "already_exists",
            ErrorKind::Timeout => "timeout",
            ErrorKind::NetworkError => "network_error",
            ErrorKind::TlsError => "tls_error",
            ErrorKind::ConfigError => "config_error",
            ErrorKind::InternalError => "internal_error",
            ErrorKind::BuildFailed => "build_failed",
            ErrorKind::BuildTimeout => "build_timeout",
            ErrorKind::BuildInProgress => "build_in_progress",
            ErrorKind::UntrustedProject => "untrusted_project",
            ErrorKind::MultibuildFlavorRequired => "multibuild_flavor_required",
            ErrorKind::UnsupportedArch => "unsupported_arch",
            ErrorKind::UnsupportedOs => "unsupported_os",
            ErrorKind::ImageUnavailable => "image_unavailable",
            ErrorKind::CgroupUnavailable => "cgroup_unavailable",
            ErrorKind::CacheCorrupt => "cache_corrupt",
            ErrorKind::BuildRootInUse => "build_root_in_use",
            ErrorKind::NotAGeectlBuildRoot => "not_a_geectl_build_root",
            ErrorKind::ServiceFailed => "service_failed",
            ErrorKind::SpecCleanerFailed => "spec_cleaner_failed",
            ErrorKind::PrecheckinFailed => "precheckin_failed",
            ErrorKind::PrecheckinNotIdempotent => "precheckin_not_idempotent",
            ErrorKind::ValidationFailed => "validation_failed",
            ErrorKind::WorkingCopyNotFound => "working_copy_not_found",
            ErrorKind::WorkingCopyOutdated => "working_copy_outdated",
            ErrorKind::WorkingCopyInconsistent => "working_copy_inconsistent",
            ErrorKind::ProjectMetaChanged => "project_meta_changed",
            ErrorKind::PrePushCheckFailed => "pre_push_check_failed",
            ErrorKind::FileConflict => "file_conflict",
            ErrorKind::NothingToCommit => "nothing_to_commit",
            ErrorKind::CommitInputsChanged => "commit_inputs_changed",
            ErrorKind::NoGit => "no_git",
            ErrorKind::TooManyRepositories => "too_many_repositories",
            ErrorKind::MaintainedProductWrite => "maintained_product_write",
            ErrorKind::ScmsyncFedTarget => "scmsync_fed_target",
            ErrorKind::DevelProjectWrite => "devel_project_write",
        }
    }

    /// What happened, in one sentence.
    pub fn message(self) -> &'static str {
        match self {
            ErrorKind::NotFound => "the requested resource does not exist",
            ErrorKind::AuthFailed => "authentication failed",
            ErrorKind::ServerError => "the server returned an error",
            ErrorKind::Redirect => "the server redirected the request",
            ErrorKind::ResultLimitExceeded => {
                "the search returned more results than the server allows"
            }
            ErrorKind::SearchTooBroad => {
                "the search matches more results than the bounded read allows"
            }
            ErrorKind::InvalidInput => "the input is invalid",
            ErrorKind::UnsupportedFlagForBackend => "the flag is not supported on this backend",
            ErrorKind::AlreadyExists => "the resource already exists",
            ErrorKind::Timeout => "the request timed out",
            ErrorKind::NetworkError => "a network error occurred",
            ErrorKind::TlsError => "TLS verification failed",
            ErrorKind::ConfigError => "the configuration is invalid",
            ErrorKind::InternalError => "an internal error occurred",
            ErrorKind::BuildFailed => "the local build failed",
            ErrorKind::BuildTimeout => "the local build timed out",
            ErrorKind::BuildInProgress => "a build of this package is already running",
            ErrorKind::UntrustedProject => "the build pulls dependencies from an untrusted project",
            ErrorKind::MultibuildFlavorRequired => {
                "the package is multibuild and no flavor was given"
            }
            ErrorKind::UnsupportedArch => "the requested architecture is not the host architecture",
            ErrorKind::UnsupportedOs => "the host operating system is not supported",
            ErrorKind::ImageUnavailable => "the build image could not be pulled or resolved",
            ErrorKind::CgroupUnavailable => {
                "the container runtime could not apply the cgroup limits"
            }
            ErrorKind::CacheCorrupt => "a cached package failed its hdrmd5 check",
            ErrorKind::BuildRootInUse => "the build root is in use",
            ErrorKind::NotAGeectlBuildRoot => "the directory is not a geectl build root",
            ErrorKind::ServiceFailed => "a source service failed",
            ErrorKind::SpecCleanerFailed => "spec-cleaner failed",
            ErrorKind::PrecheckinFailed => "pre_checkin.sh failed",
            ErrorKind::PrecheckinNotIdempotent => {
                "pre_checkin.sh is not idempotent: a second run changed files"
            }
            ErrorKind::ValidationFailed => "the validation failed",
            ErrorKind::WorkingCopyNotFound => "the directory is not a geectl working copy",
            ErrorKind::WorkingCopyOutdated => "the checkout's base revision is behind the server",
            ErrorKind::WorkingCopyInconsistent => "the checkout is not in a usable state",
            ErrorKind::ProjectMetaChanged => "the project meta changed while it was being edited",
            ErrorKind::PrePushCheckFailed => "a pre-push sanity check failed",
            ErrorKind::FileConflict => "a merge conflict is left in the working tree",
            ErrorKind::NothingToCommit => "there is nothing to commit",
            ErrorKind::CommitInputsChanged => "files changed during the commit",
            ErrorKind::NoGit => "the git binary is not on PATH",
            ErrorKind::TooManyRepositories => {
                "the project has more repositories than the operation supports"
            }
            ErrorKind::MaintainedProductWrite => "writing into a maintained product is refused",
            ErrorKind::ScmsyncFedTarget => "filing into a scmsync-fed target is refused",
            ErrorKind::DevelProjectWrite => "writing directly into a devel project is refused",
        }
    }

    /// What the caller should do about it.
    pub fn remediation(self) -> &'static str {
        match self {
            ErrorKind::NotFound => "check the project, package, or request name and retry",
            ErrorKind::AuthFailed => {
                "check the credentials (environment variables or mounted secret file) and retry"
            }
            ErrorKind::ServerError => "retry later; if it persists, the server is at fault",
            ErrorKind::Redirect => {
                "automatic redirects are disabled; request the redirect target directly"
            }
            ErrorKind::ResultLimitExceeded => {
                "narrow the search (fewer states, a project or package filter), or fetch ids only via the /search/.../id endpoint"
            }
            ErrorKind::SearchTooBroad => {
                "narrow the search (fewer states, a creator, or a reviewer) and retry"
            }
            ErrorKind::InvalidInput => "fix the input and retry; see --help for the expected form",
            ErrorKind::UnsupportedFlagForBackend => {
                "drop the flag, or scope the call to the backend that supports it"
            }
            ErrorKind::AlreadyExists => {
                "reuse the existing resource, or pick another name and retry"
            }
            ErrorKind::Timeout => "retry; if it persists, the server may be slow or unreachable",
            ErrorKind::NetworkError => "check the network and the server address, then retry",
            ErrorKind::TlsError => {
                "do not disable verification; check the server certificate and the trust store"
            }
            ErrorKind::ConfigError => {
                "check the configuration (flag, environment variable, or config file) and retry"
            }
            ErrorKind::InternalError => "this is a bug; report it with the error code",
            ErrorKind::BuildFailed => {
                "read the build log at the recorded path; fix the failure and retry, passing --clean after a failure"
            }
            ErrorKind::BuildTimeout => {
                "raise the timeout for big packages; the partial log is preserved at the recorded path"
            }
            ErrorKind::BuildInProgress => {
                "wait for the running build to finish, then retry"
            }
            ErrorKind::UntrustedProject => {
                "only the caller's own home: project and non-home: projects are trusted; a foreign home: project's packages run code in the build root; pass --trust-all-projects to allow them"
            }
            ErrorKind::MultibuildFlavorRequired => {
                "pass one flavor; one invocation builds one flavor"
            }
            ErrorKind::UnsupportedArch => {
                "build it on the server with the build leaves; the submit is not blocked on the build result — the result is visible on the submission and checked at the accepting step"
            }
            ErrorKind::UnsupportedOs => {
                "the periodic schedule ships only on Linux, macOS and Windows"
            }
            ErrorKind::ImageUnavailable => {
                "check the network and the image name, then retry"
            }
            ErrorKind::CgroupUnavailable => {
                "enable the memory controller for the user slice (systemctl set-property user.slice MemoryAccounting=yes), then retry; the memory limit is skipped when the controller is not delegated"
            }
            ErrorKind::CacheCorrupt => {
                "the file is re-downloaded once, then refused; delete the cache file and retry"
            }
            ErrorKind::BuildRootInUse => {
                "wait for the running build, then retry the destructive operation"
            }
            ErrorKind::NotAGeectlBuildRoot => {
                "pass a directory created by a geectl build (it carries the marker file)"
            }
            ErrorKind::ServiceFailed => {
                "read the failing service's output in the run record; fix the service or its inputs and retry"
            }
            ErrorKind::SpecCleanerFailed => {
                "read spec-cleaner's output in the result; fix the spec or the spec-cleaner inputs and retry"
            }
            ErrorKind::PrecheckinFailed => {
                "read the script's output in the run record; fix pre_checkin.sh and retry"
            }
            ErrorKind::PrecheckinNotIdempotent => {
                "make pre_checkin.sh idempotent — a generated file must be identical after the second run; never hand-edit a generated file"
            }
            ErrorKind::ValidationFailed => "fix the findings and retry",
            ErrorKind::WorkingCopyNotFound => {
                "run checkout PROJECT PACKAGE first; it creates the checkout under the current directory"
            }
            ErrorKind::WorkingCopyOutdated => {
                "run update to rebase onto the latest base, then retry the commit"
            }
            ErrorKind::WorkingCopyInconsistent => {
                "check the checkout out again into a fresh directory; a fresh checkout replaces repair, and any local edits and unpushed commits in this checkout are lost"
            }
            ErrorKind::ProjectMetaChanged => {
                "retry the operation — the meta changed under the edit, so the change was not applied"
            }
            ErrorKind::PrePushCheckFailed => "fix the named check and retry the commit",
            ErrorKind::FileConflict => {
                "resolve the conflicted files, then run resolve to mark them resolved"
            }
            ErrorKind::NothingToCommit => {
                "stage a change with add first, or check status for what is staged"
            }
            ErrorKind::CommitInputsChanged => {
                "run the commit again; no revision landed"
            }
            ErrorKind::NoGit => "install git and retry",
            ErrorKind::TooManyRepositories => {
                "split the repositories across smaller projects"
            }
            ErrorKind::MaintainedProductWrite => {
                "branch the package with maintenance maintenance-branch and file it with request file-maintenance-incident instead of writing into the maintained product"
            }
            ErrorKind::ScmsyncFedTarget => {
                "file against the git source the target syncs from instead; a scmsync-fed project takes no submit requests"
            }
            ErrorKind::DevelProjectWrite => {
                "branch the package into your home project and file it from there, or pass --force to write into the devel project directly"
            }
        }
    }

    /// The process exit code for this kind. Distinct per kind, so a caller
    /// can implement retry-on-transient vs fail-fast-on-input policy.
    pub fn exit_code(self) -> i32 {
        match self {
            ErrorKind::InternalError => 1,
            ErrorKind::InvalidInput => 2,
            ErrorKind::UnsupportedFlagForBackend => 38,
            ErrorKind::NotFound => 3,
            ErrorKind::AuthFailed => 4,
            ErrorKind::Timeout => 5,
            ErrorKind::ServerError => 6,
            ErrorKind::Redirect => 45,
            ErrorKind::ResultLimitExceeded => 23,
            ErrorKind::SearchTooBroad => 39,
            ErrorKind::NetworkError => 7,
            ErrorKind::TlsError => 8,
            ErrorKind::ConfigError => 9,
            ErrorKind::AlreadyExists => 10,
            ErrorKind::BuildFailed => 11,
            ErrorKind::BuildTimeout => 12,
            ErrorKind::BuildInProgress => 13,
            ErrorKind::UntrustedProject => 14,
            ErrorKind::MultibuildFlavorRequired => 15,
            ErrorKind::UnsupportedArch => 16,
            // Exit 17 is unused: it belonged to a removed kind and
            // is never reused.
            ErrorKind::ImageUnavailable => 18,
            ErrorKind::CgroupUnavailable => 44,
            ErrorKind::CacheCorrupt => 19,
            ErrorKind::BuildRootInUse => 20,
            ErrorKind::NotAGeectlBuildRoot => 21,
            ErrorKind::ServiceFailed => 22,
            ErrorKind::SpecCleanerFailed => 36,
            ErrorKind::PrecheckinFailed => 37,
            ErrorKind::PrecheckinNotIdempotent => 41,
            ErrorKind::ValidationFailed => 24,
            ErrorKind::WorkingCopyNotFound => 25,
            ErrorKind::WorkingCopyOutdated => 26,
            ErrorKind::WorkingCopyInconsistent => 27,
            ErrorKind::ProjectMetaChanged => 46,
            ErrorKind::PrePushCheckFailed => 34,
            ErrorKind::FileConflict => 28,
            // Exit 29 is unused: it belonged to a removed kind and
            // is never reused.
            ErrorKind::NothingToCommit => 30,
            ErrorKind::CommitInputsChanged => 35,
            ErrorKind::NoGit => 31,
            ErrorKind::TooManyRepositories => 32,
            ErrorKind::UnsupportedOs => 33,
            ErrorKind::MaintainedProductWrite => 40,
            ErrorKind::ScmsyncFedTarget => 42,
            ErrorKind::DevelProjectWrite => 43,
        }
    }

    /// Every kind, for the exhaustive render test.
    pub fn all() -> &'static [ErrorKind] {
        &[
            ErrorKind::NotFound,
            ErrorKind::AuthFailed,
            ErrorKind::ServerError,
            ErrorKind::Redirect,
            ErrorKind::ResultLimitExceeded,
            ErrorKind::SearchTooBroad,
            ErrorKind::InvalidInput,
            ErrorKind::UnsupportedFlagForBackend,
            ErrorKind::AlreadyExists,
            ErrorKind::Timeout,
            ErrorKind::NetworkError,
            ErrorKind::TlsError,
            ErrorKind::ConfigError,
            ErrorKind::InternalError,
            ErrorKind::BuildFailed,
            ErrorKind::BuildTimeout,
            ErrorKind::BuildInProgress,
            ErrorKind::UntrustedProject,
            ErrorKind::MultibuildFlavorRequired,
            ErrorKind::UnsupportedArch,
            ErrorKind::ImageUnavailable,
            ErrorKind::CgroupUnavailable,
            ErrorKind::CacheCorrupt,
            ErrorKind::BuildRootInUse,
            ErrorKind::NotAGeectlBuildRoot,
            ErrorKind::ServiceFailed,
            ErrorKind::SpecCleanerFailed,
            ErrorKind::PrecheckinFailed,
            ErrorKind::PrecheckinNotIdempotent,
            ErrorKind::ValidationFailed,
            ErrorKind::WorkingCopyNotFound,
            ErrorKind::WorkingCopyOutdated,
            ErrorKind::WorkingCopyInconsistent,
            ErrorKind::ProjectMetaChanged,
            ErrorKind::PrePushCheckFailed,
            ErrorKind::FileConflict,
            ErrorKind::NothingToCommit,
            ErrorKind::CommitInputsChanged,
            ErrorKind::NoGit,
            ErrorKind::TooManyRepositories,
            ErrorKind::UnsupportedOs,
            ErrorKind::MaintainedProductWrite,
            ErrorKind::ScmsyncFedTarget,
            ErrorKind::DevelProjectWrite,
        ]
    }
}

/// A geectl error: a kind from the store plus the context of this instance
/// (what resource, what request). The context is data, never a second
/// error identity — callers match on `kind`, not on the context string.
#[derive(Debug, Clone)]
pub struct GeectlError {
    pub kind: ErrorKind,
    /// Context for this instance (e.g. the URL, the package name). May be
    /// empty. Never contains a credential. A malformed server response
    /// may carry a bounded, redacted preview of what was received
    /// (see `debug::format_body_preview`), so the failure is
    /// diagnosable; never an unbounded document.
    /// `to_json()` omits it when empty; there is no serde field attribute
    /// here because `Serialize` is implemented manually (see below).
    pub context: String,
    /// The remediation for this instance: the one action that
    /// fixes this failure, when it is known. `None` falls back to
    /// the kind's generic remediation. Set only when the instance
    /// knows better than the kind — a refusal that names the exact
    /// command that unblocks it, for example. Never contains a
    /// credential. Rendered as the single `remediation` line in
    /// text and the `remediation` field in JSON, never alongside
    /// the kind's generic line.
    pub remediation: Option<String>,
    /// What this failure says about whether the mutation
    /// landed, when it says anything at all. One value only: a
    /// request either may have applied, or is proven to have
    /// created the resource — never both, so no consumer ever
    /// has to pick a precedence between them. An in-process
    /// signal for the caller's leftover handling — never part
    /// of the JSON payload or the display text.
    mutation_signal: MutationSignal,
    /// The blocking reasons behind a delete-guard refusal, one
    /// entry per blocker: a guard that refuses names every reason
    /// it found, and the error carries them as structured data so
    /// callers (and tests) can tell the arms apart without
    /// matching the rendered message. Empty for every other
    /// error. An in-process signal — never part of the JSON
    /// payload or the display text.
    pub refusal_blockers: Vec<String>,
    /// The HTTP status that produced this error, when it came from
    /// an HTTP response — the typed datum that distinguishes
    /// statuses sharing one kind (a 401 from a 403 under
    /// `AuthFailed`). `None` when the error did not come from an
    /// HTTP response, or the status is not recorded. Callers match
    /// on this, never on the context string, which only happens to
    /// carry the code in its message. Never rendered: the JSON
    /// shape stays `code`/`message`/`remediation`/`context`.
    pub status: Option<u16>,
}

/// Whether a failed mutating request left anything behind.
/// One value only, so the two outcomes can never both be set
/// on one error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MutationSignal {
    /// No signal: the failure says nothing about whether the
    /// mutation landed (or the request never went out).
    None,
    /// The request may have applied although its response was
    /// lost: a mutating call that failed at the transport, so
    /// the caller cannot tell whether the mutation landed. Set
    /// only where the request was actually sent.
    MayHaveApplied,
    /// The resource was created and the error already carries
    /// the delete-and-rerun remedy (a generate read-back
    /// failure: the create answered 201, the read-back failed).
    /// The caller returns it as-is, never wraps it again or
    /// downgrades it to "may have been created".
    CreationProven,
}

impl GeectlError {
    pub fn new(kind: ErrorKind, context: impl Into<String>) -> Self {
        GeectlError {
            kind,
            context: context.into(),
            remediation: None,
            mutation_signal: MutationSignal::None,
            refusal_blockers: Vec::new(),
            status: None,
        }
    }

    /// Attach the HTTP status that produced this error. The
    /// transport attaches it when mapping a non-2xx response, so
    /// a caller can tell a 403 permission refusal from a 401 bad
    /// token without parsing the context string.
    pub fn with_status(mut self, status: u16) -> Self {
        self.status = Some(status);
        self
    }

    /// Attach the HTTP status when there is one; `None` leaves
    /// the error without a recorded status. The shape
    /// error-wrapping call sites use to carry a wrapped error's
    /// status through a new context.
    pub fn with_status_opt(mut self, status: Option<u16>) -> Self {
        self.status = status;
        self
    }

    /// The HTTP status that produced this error, when recorded.
    pub fn status(&self) -> Option<u16> {
        self.status
    }

    /// Attach this instance's remediation: the one action that
    /// fixes this failure. It replaces the kind's generic
    /// remediation in both renderings; the generic line never
    /// prints alongside it.
    pub fn with_remediation(self, remediation: impl Into<String>) -> Self {
        self.with_remediation_opt(Some(remediation.into()))
    }

    /// Attach this instance's remediation when there is one;
    /// `None` keeps the kind's generic remediation. The shape
    /// error-wrapping call sites use to carry a wrapped error's
    /// remediation through a new context.
    pub fn with_remediation_opt(mut self, remediation: Option<String>) -> Self {
        self.remediation = remediation;
        self
    }

    /// Mark this error as one whose mutating request may have
    /// applied although its response was lost. The caller that
    /// sent the request sets this; a failure before the request
    /// leaves it false. Setting it clears any creation-proven
    /// signal: the two are one value, never both.
    pub fn with_may_have_applied(mut self) -> Self {
        self.mutation_signal = MutationSignal::MayHaveApplied;
        self
    }

    /// Whether the failed request may have applied server-side.
    pub fn may_have_applied(&self) -> bool {
        self.mutation_signal == MutationSignal::MayHaveApplied
    }

    /// Mark this error as one that already proves the resource was
    /// created and already carries the remedy (a generate
    /// read-back failure). Setting it clears any may-have-applied
    /// signal: the two are one value, never both.
    pub fn with_creation_proven(mut self) -> Self {
        self.mutation_signal = MutationSignal::CreationProven;
        self
    }

    /// Whether this error already proves the resource was created.
    pub fn creation_proven(&self) -> bool {
        self.mutation_signal == MutationSignal::CreationProven
    }

    /// Attach the blocking reasons behind a delete-guard
    /// refusal, one entry per blocker.
    pub fn with_refusal_blockers(mut self, blockers: Vec<String>) -> Self {
        self.refusal_blockers = blockers;
        self
    }

    /// The blocking reasons behind a delete-guard refusal, when
    /// this error is one; empty otherwise.
    pub fn refusal_blockers(&self) -> &[String] {
        &self.refusal_blockers
    }

    /// Re-wrap this error in a new context, keeping everything
    /// else: the new context names the failure, the remediation
    /// still names the fix, and the mutation signal and refusal
    /// blockers ride along unchanged. It mutates in place, so a
    /// signal added later is carried too — the rebuild cannot
    /// drop it.
    pub fn with_context(mut self, context: impl Into<String>) -> Self {
        self.context = context.into();
        self
    }

    /// This instance's remediation, when one was attached.
    pub fn remediation_opt(&self) -> Option<&str> {
        self.remediation.as_deref()
    }

    /// The remediation to render: this instance's, else the kind's
    /// generic one.
    pub fn remediation(&self) -> &str {
        self.remediation
            .as_deref()
            .unwrap_or_else(|| self.kind.remediation())
    }

    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    pub fn exit_code(&self) -> i32 {
        self.kind.exit_code()
    }

    /// The JSON payload written to stdout on failure. The shape is stable:
    /// `{"error": {"code": ..., "message": ..., "remediation": ...,
    /// "context": ...}}`. `context` is omitted when empty.
    /// `remediation` is this instance's remediation when one was
    /// attached, else the kind's generic remediation — one field,
    /// never both.
    pub fn to_json(&self) -> serde_json::Value {
        let mut error = serde_json::json!({
            "code": self.kind.code(),
            "message": self.kind.message(),
            "remediation": self.remediation(),
        });
        if !self.context.is_empty() {
            error["context"] = serde_json::Value::String(self.context.clone());
        }
        serde_json::json!({ "error": error })
    }
}

/// `Serialize` delegates to [`GeectlError::to_json`], so the serde
/// form is the same stable shape as the JSON payload on stdout
/// (`{"error": {"code", "message", "remediation", "context"}}`). A
/// derived `Serialize` would instead emit `{"kind", "context"}` and
/// diverge from the contract.
impl Serialize for GeectlError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.to_json().serialize(serializer)
    }
}

impl fmt::Display for GeectlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.context.is_empty() {
            write!(f, "{}: {}", self.kind.code(), self.kind.message())
        } else {
            write!(
                f,
                "{}: {} ({})",
                self.kind.code(),
                self.kind.message(),
                self.context
            )
        }
    }
}

impl std::error::Error for GeectlError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutation_signals_survive_rewrap_and_stay_out_of_json() {
        let err = GeectlError::new(ErrorKind::ServerError, "put failed").with_may_have_applied();
        assert!(err.may_have_applied());
        assert!(!err.creation_proven());
        let rewrapped = err.with_context("create package");
        assert!(rewrapped.may_have_applied());
        assert!(rewrapped.to_json()["error"]
            .get("may_have_applied")
            .is_none());
        let proven =
            GeectlError::new(ErrorKind::ServerError, "read back failed").with_creation_proven();
        assert!(proven.creation_proven());
        assert!(!proven.may_have_applied());
        assert!(proven.to_json()["error"].get("creation_proven").is_none());
        let rewrapped_proven = proven.with_context("create repo");
        assert!(rewrapped_proven.creation_proven());
        assert!(!rewrapped_proven.may_have_applied());
    }

    #[test]
    fn mutation_signals_are_exclusive() {
        // One value only: setting the second signal clears the
        // first, in both directions, so no consumer ever sees
        // both set and has to pick a precedence.
        let err = GeectlError::new(ErrorKind::ServerError, "put failed")
            .with_may_have_applied()
            .with_creation_proven();
        assert!(err.creation_proven());
        assert!(!err.may_have_applied());
        let err = GeectlError::new(ErrorKind::ServerError, "put failed")
            .with_creation_proven()
            .with_may_have_applied();
        assert!(err.may_have_applied());
        assert!(!err.creation_proven());
    }

    #[test]
    fn refusal_blockers_survive_rewrap_and_stay_out_of_json() {
        let err = GeectlError::new(ErrorKind::InvalidInput, "refusing to delete x")
            .with_refusal_blockers(vec!["in Factory".to_string()]);
        assert_eq!(err.refusal_blockers().len(), 1);
        assert_eq!(err.refusal_blockers()[0], "in Factory");
        let rewrapped = err.with_context("delete guard");
        assert_eq!(rewrapped.refusal_blockers().len(), 1);
        assert_eq!(rewrapped.refusal_blockers()[0], "in Factory");
        assert!(rewrapped.to_json()["error"]
            .get("refusal_blockers")
            .is_none());
    }

    #[test]
    fn every_kind_renders_without_panicking() {
        // The error path must work when everything else is already broken.
        for kind in ErrorKind::all() {
            let err = GeectlError::new(*kind, "test context");
            let _ = err.to_string();
            let json = err.to_json();
            assert_eq!(json["error"]["code"], kind.code());
            assert_eq!(json["error"]["message"], kind.message());
            assert_eq!(json["error"]["remediation"], kind.remediation());
            assert_eq!(json["error"]["context"], "test context");
            assert!(kind.exit_code() > 0);
        }
    }

    #[test]
    fn empty_context_is_omitted_from_json() {
        let err = GeectlError::new(ErrorKind::NotFound, "");
        let json = err.to_json();
        assert!(json["error"].get("context").is_none());
        assert_eq!(
            err.to_string(),
            "not_found: the requested resource does not exist"
        );
    }

    #[test]
    fn per_instance_remediation_replaces_the_kind_default() {
        // One authoritative hint: the instance remediation is the
        // JSON `remediation` field and the kind's generic line is
        // gone, not buried in `context` or printed alongside.
        let err = GeectlError::new(ErrorKind::InvalidInput, "refusing to forward a/b")
            .with_remediation("record the devel project first: geectl request file-change-devel");
        assert_eq!(
            err.remediation(),
            "record the devel project first: geectl request file-change-devel"
        );
        let json = err.to_json();
        assert_eq!(
            json["error"]["remediation"],
            "record the devel project first: geectl request file-change-devel"
        );
        assert!(!json["error"]["remediation"]
            .as_str()
            .unwrap()
            .contains("fix the input"));
        assert_eq!(json["error"]["context"], "refusing to forward a/b");
        assert!(!err.to_string().contains("record the devel project"));
        // Without an instance remediation the kind default stands,
        // and `with_remediation_opt(None)` keeps it.
        let bare = GeectlError::new(ErrorKind::InvalidInput, "bad name");
        assert_eq!(bare.remediation(), ErrorKind::InvalidInput.remediation());
        let kept = bare.with_remediation_opt(None);
        assert_eq!(kept.remediation(), ErrorKind::InvalidInput.remediation());
        assert!(kept.remediation_opt().is_none());
    }

    #[test]
    fn with_status_opt_carries_a_status_and_keeps_none() {
        let err = GeectlError::new(ErrorKind::AuthFailed, "forbidden").with_status_opt(Some(403));
        assert_eq!(err.status(), Some(403));
        let bare = GeectlError::new(ErrorKind::AuthFailed, "forbidden").with_status_opt(None);
        assert_eq!(bare.status(), None);
    }

    #[test]
    fn serialize_matches_to_json() {
        // The serde form must be the same shape as to_json(): a
        // derived Serialize would emit {"kind", "context"} instead.
        let err = GeectlError::new(ErrorKind::NotFound, "test context");
        let via_serde: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&err).unwrap()).unwrap();
        assert_eq!(via_serde, err.to_json());
        // And the empty-context omission holds in both forms.
        let err = GeectlError::new(ErrorKind::NotFound, "");
        let via_serde: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&err).unwrap()).unwrap();
        assert_eq!(via_serde, err.to_json());
    }

    #[test]
    fn exit_codes_are_distinct() {
        let mut codes: Vec<i32> = ErrorKind::all().iter().map(|k| k.exit_code()).collect();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), ErrorKind::all().len());
    }

    #[test]
    fn serde_name_matches_code_for_every_kind() {
        // The derived serde name and the stable code() are one
        // value: the serde form is what `skipped_items[].kind`
        // and any other serialized kind carries, so a new kind
        // that renames one without the other breaks the JSON
        // contract without any test noticing.
        // The count is the tripwire: `all()` is hand-maintained,
        // so a variant added to the enum but forgotten there would
        // silently escape the pin below. Bump it with the variant.
        assert_eq!(ErrorKind::all().len(), 44);
        for kind in ErrorKind::all() {
            let serialized = serde_json::to_string(kind).unwrap();
            assert_eq!(serialized, format!("\"{}\"", kind.code()));
            let round_tripped: ErrorKind = serde_json::from_str(&serialized).unwrap();
            assert_eq!(round_tripped, *kind);
        }
    }
}
