//! `pull-request` — the unified pull-request command group: read OBS
//! submit requests and Gitea pull requests as one surface.
//!
//! Thin over `PullRequestClient` like the OBS groups are over
//! `ObsClient`: the flags mirror the library parameters, the JSON
//! payload carries the typed values, and the text renderer prints
//! the same values in a human-readable form.
//!
//! Reads are always live; the act leaves (`approve`,
//! `request-changes`, `comment`, `edit`, `request-review`,
//! `cancel-review-request`, `merge`, `decline`, `withdraw`,
//! `reopen`, `submit`, `cleanup`) are
//! dry-run by default and mutate only with the global `--live`.
//! `submit` files from the working copy in the current directory:
//! an OBS submit request from an OBS-native checkout, a Gitea pull
//! request from a git-backed one — the checkout's backend decides,
//! no flag does.
//! A read or a live act on an arm needs that arm's
//! credentials — OBS credentials for `obs:` handles, the
//! Gitea Bearer token for `gitea:` handles — and fails closed
//! naming them when they are missing. `search` with no `--backend`
//! runs both arms, OBS first then Gitea, so it needs both sets of
//! credentials; scope with `--backend` when only one is configured. `--repo` needs
//! `--backend gitea`.
//!
//! Credentials resolve once per call: a half-configured,
//! conflicting, or malformed set fails fast with a configuration
//! error before any work, and a call that discards its credentials
//! resolves to none when nothing is configured for any scope at
//! all — a dry-run act plans without them, while an operation that
//! needs credentials fails closed without them.
//!
//! Coordinate header (design rule 1): every text rendering opens
//! with one header line echoing the query coordinates — the
//! reference for `show`, the filters for `search`. Tables stay as
//! designed.
//!
//! Documented omissions (not gaps): `show` text carries no title
//! or description when the PR has none (empty reads as absent),
//! and no source or target line when the endpoint is empty (a
//! delete request has no source); the JSON payload remains the
//! complete record in every case. The search table carries no
//! title (long free text) and no review detail — those are a
//! `show` call away.

use crate::auth::{Credentials, EnvGiteaAuth};
use crate::config;
use crate::debug::{strip_terminal_controls, strip_terminal_controls_marked, Debug};
use crate::error::{ErrorKind, GeectlError};
use crate::gitea::{
    parse_gitea_repo, parse_scmsync_url, validate_gitea_base, GiteaClient, GiteaMergeMethod,
};
use crate::http::{Timeout, UreqClient};
use crate::local_build::LocalBuild;
use crate::obs::{
    AcceptCleanupOutcome, DryRun, FreshnessOutcome, ObsClient, RequestAction, RequestState,
    ReviewTarget, VerdictScope,
};
use crate::pull_request::{
    ActOutcome, MergeCleanupOutcome, MergeForwardOutcome, MergeOptions, MergeOutcome,
    PrBuildStatus, PrStaging, PullRequest, PullRequestBackend, PullRequestClient,
    PullRequestEndpoint, PullRequestRef, PullRequestSearch, PullRequestStatus, PullRequestSummary,
    ReviewComment, ReviewOpinion, ReviewRequestOutcome, SkippedSearchItem, SubmitFiling,
    SubmitTarget, Submitted,
};
use crate::working_copy::{self, Backend};
use clap::{Args, Subcommand};
use serde::Serialize;
use serde_json::{json, Value};

/// The `pull-request` subcommands. Names are the library operation
/// names in kebab-case, grouped under the top-level noun.
#[derive(Debug, Subcommand)]
pub enum PullRequestCommand {
    /// Show one pull request: `obs:<id>` or
    /// `gitea:<owner>/<repo>#<number>`.
    Show {
        /// The pull-request handle: `obs:<id>` or
        /// `gitea:<owner>/<repo>#<number>`.
        reference: String,
    },
    /// Show the diff of a pull request: the unified diff, like
    /// `request diff`. `--xml` is the OBS-only escape hatch: the
    /// OBS arm renders the request XML with the diff injected,
    /// and `--xml` is refused on a Gitea pull request, which has
    /// no request XML. A read, always live.
    Diff {
        /// The pull-request handle: `obs:<id>` or
        /// `gitea:<owner>/<repo>#<number>`.
        reference: String,
        /// Render the OBS request XML with the diff injected,
        /// instead of the bare diff — the OBS-only escape hatch.
        /// Refused on a Gitea ref.
        #[arg(long)]
        xml: bool,
    },
    /// Search pull requests: OBS submit requests and Gitea pull
    /// requests as one list, OBS first then Gitea. With no
    /// `--backend` both arms run; `--backend` scopes to one.
    Search(SearchArgs),
    /// Approve a pull request as the review asked of the target:
    /// with no target flag, as the review asked of the acting
    /// user (OBS) or the token owner (Gitea). Dry-run by default;
    /// mutates only with `--live`.
    Approve(ReviewActArgs),
    /// Ask for changes on a pull request, as `approve` but with
    /// the review declined instead of accepted. Dry-run by
    /// default; mutates only with `--live`.
    RequestChanges(ReviewActArgs),
    /// Comment on a pull request. Dry-run by default; mutates
    /// only with `--live`.
    Comment(CommentArgs),
    /// Edit a pull request's title and body. Dry-run by default;
    /// mutates only with `--live`. Gitea only: an OBS submit
    /// request has no title or body to edit.
    Edit(EditArgs),
    /// List the comments on a pull request, oldest first. A read,
    /// always live.
    Comments {
        /// The pull-request handle: `obs:<id>` or
        /// `gitea:<owner>/<repo>#<number>`.
        reference: String,
    },
    /// Report the build status of a Gitea pull request's staged
    /// build: the judged verdict for the package the staging bot
    /// builds in the staging project. A read, always live. An OBS
    /// handle is refused: the staging read is a Gitea pull-request
    /// read.
    PrBuildStatus(PrBuildStatusArgs),
    /// Report the staging-project state of a Gitea pull request:
    /// the staging project and package the staging bot builds the
    /// pull request in, with the project's build-results matrix. A
    /// read, always live. An OBS handle is refused: the staging
    /// read is a Gitea pull-request read.
    PrStaging {
        /// The pull-request handle: `gitea:<owner>/<repo>#<number>`.
        reference: String,
    },
    /// Ask reviewers to review a pull request. Dry-run by
    /// default; mutates only with `--live`. On OBS the review
    /// is asked of each reviewer by user, with `--comment` as
    /// the required reason; a missing or empty reason is
    /// refused before any mutation. A repeated name is asked
    /// once, and a reviewer who already has a pending review
    /// is skipped — named in the text and in the payload's
    /// `skipped` list (`null` in dry-run, which performs no
    /// read); when every named reviewer already has a pending
    /// review the ask is refused. A re-ask after an accepted
    /// or declined review is a fresh ask. On Gitea the ask is
    /// the `requested_reviewers` POST, which carries no
    /// comment.
    RequestReview(RequestReviewArgs),
    /// Cancel pending review requests on a pull request. Dry-run
    /// by default; mutates only with `--live`. On OBS the cancel
    /// fails closed.
    CancelReviewRequest(CancelArgs),
    /// Merge a pull request. On OBS this accepts the submit
    /// request and forwards it to its link parent; a refused
    /// forward is reported and the accepted request stands. On
    /// Gitea the forward is resolved and validated before the
    /// merge lands, and the merged pull request is forwarded to
    /// its link parent too, unless `--no-forward` is given. The
    /// forwarded request's `.changes` entry is the original
    /// description on the OBS arm and the pull request's text on
    /// the Gitea arm, overridable with `-m` / `--forward-message`.
    /// Dry-run by default; mutates only with `--live`.
    Merge(MergeArgs),
    /// Decline a pull request. On OBS this changes the request
    /// state to declined; on Gitea it closes the pull request.
    /// Dry-run by default; mutates only with `--live`.
    Decline(LevelCommentArgs),
    /// Withdraw a pull request. On OBS this revokes the request;
    /// on Gitea it closes the pull request. Dry-run by default;
    /// mutates only with `--live`.
    Withdraw(LevelCommentArgs),
    /// Reopen a pull request. On OBS this changes a declined
    /// request back to `new`; on Gitea it reopens the closed pull
    /// request. Dry-run by default; mutates only with `--live`.
    Reopen {
        /// The pull-request handle: `obs:<id>` or
        /// `gitea:<owner>/<repo>#<number>`.
        reference: String,
    },
    /// File a submission from the working copy in the current
    /// directory: an OBS submit request from an OBS-native
    /// checkout, a Gitea pull request from a git-backed one. The
    /// checkout's backend decides; the other arm's flags are
    /// refused, except the submission text: `--title`/`--body`
    /// work on both arms, and on OBS they compose `--description`
    /// (the title as the headline, the body after a blank line).
    /// Dry-run by default; mutates only with `--live`.
    Submit(SubmitArgs),
    /// Clean the local build roots for the submit request or pull
    /// request filed from the working copy in the current
    /// directory, when that request is accepted (OBS) or merged
    /// (Gitea). The reference was recorded by `submit` in the
    /// checkout; the leaf reads the state once and wipes the
    /// roots only on `accepted`/`merged`. A request in any other
    /// state, and a checkout with nothing recorded, delete
    /// nothing. A dry run plans from the local record alone, with
    /// no server read. Dry-run by default; mutates only with `--live`.
    Cleanup,
}

/// Arguments for `pull-request submit`: the OBS arm's flags and
/// the Gitea arm's flags in one set, each arm taking its own —
/// except the submission text, which is one pair on both arms:
/// `--title`/`--body` is the pull request title and body on
/// Gitea, and on OBS it composes `--description` (the title as
/// the headline, the body after a blank line). The required flags
/// are enforced per arm, after the checkout's backend is known:
/// `--target-project` and `--changes-entry` on OBS, plus
/// `--description` or `--title`/`--body`; `--base` and `--title`
/// on Gitea. When `--repo`, `--head` and `--base` are all given,
/// the Gitea filing needs no checkout at all and works from any
/// directory.
#[derive(Debug, Args)]
pub struct SubmitArgs {
    /// The project the request targets: the devel project, or
    /// openSUSE:Factory when the source is the recorded devel
    /// project and package. OBS only; required there.
    #[arg(long)]
    target_project: Option<String>,
    /// The package in the target project. OBS only; the checkout
    /// package when unset.
    #[arg(long)]
    target_package: Option<String>,
    /// The request description: one headline of at most 160
    /// characters, then `- ` lines of at most 100 characters
    /// for staging, needs, and rebuilds; 1000 characters in all.
    /// OBS only; required there unless `--title` is given (the two
    /// are spellings of the same text — pass one, not both). Values
    /// starting with `-` are taken literally: a description may open
    /// with a `- ` bullet.
    #[arg(long, allow_hyphen_values = true)]
    description: Option<String>,
    /// The one `.changes` entry for this submission. It must name
    /// every CVE passed with `--cve`. OBS only; required there.
    /// Values starting with `-` are taken literally: a `.changes`
    /// entry starts with `- `.
    #[arg(long, allow_hyphen_values = true)]
    changes_entry: Option<String>,
    /// A CVE this submission claims to fix. Repeatable; each one
    /// must be named in `--changes-entry`. OBS only.
    #[arg(long)]
    cve: Vec<String>,
    /// Keep the source branch on accept instead of deleting it.
    /// Cleanup is the default for a home source; a non-home source
    /// is refused without this flag. OBS only.
    #[arg(long)]
    without_cleanup: bool,
    /// Allow this new hard dependency to be missing from Factory
    /// when filing: repeatable, one dep name per flag. A new hard
    /// dep with no same-named Factory package is otherwise refused
    /// at file time. OBS only.
    #[arg(long)]
    allow_missing_factory_dep: Vec<String>,
    /// The repo to open the pull request in (`owner/repo`).
    /// Gitea only; the parent of the checkout's origin remote
    /// (the fork's parent, never the fork) when unset. When the
    /// checkout's origin is the target repo itself, the head comes
    /// from the checkout's `fork` remote, which must name a fork
    /// of the target.
    #[arg(long)]
    repo: Option<String>,
    /// The branch the change comes from. Gitea only; the
    /// checkout's current branch when unset. With --repo and --base
    /// given and no working copy, the head must be qualified as
    /// owner:branch — a bare head is refused.
    #[arg(long)]
    head: Option<String>,
    /// The branch the pull request targets. Gitea only; the
    /// branch the checkout tracks (its scmsync branch) when unset,
    /// else the target repo's default branch. The `factory`
    /// branch does not take pull requests.
    #[arg(long)]
    base: Option<String>,
    /// The submission title. On Gitea the pull request title,
    /// required there; on OBS the headline of the request
    /// description, in place of `--description`: at most 160
    /// characters. Values starting with `-` are taken
    /// literally.
    #[arg(long, allow_hyphen_values = true)]
    title: Option<String>,
    /// The submission body. On Gitea the pull request body; on
    /// OBS the text after the headline in the request
    /// description, in place of `--description` together with
    /// `--title`: the headline at most 160 characters, `- ` lines
    /// of at most 100 characters, 1000 characters in all. Values
    /// starting with `-` are taken literally: the body may open
    /// with a `- ` bullet.
    #[arg(long, allow_hyphen_values = true)]
    body: Option<String>,
    /// Open the pull request as a draft. Gitea only.
    #[arg(long)]
    draft: bool,
}

/// Arguments shared by `pull-request approve` and `pull-request
/// request-changes`.
#[derive(Debug, Args)]
pub struct ReviewActArgs {
    /// The pull-request handle: `obs:<id>` or
    /// `gitea:<owner>/<repo>#<number>`.
    reference: String,
    /// The message left with the review. Values starting with `-`
    /// are taken literally: a message may open with a `- ` bullet.
    #[arg(
        long = "comment",
        alias = "message",
        value_name = "COMMENT",
        allow_hyphen_values = true
    )]
    message: Option<String>,
    /// Pin the review to this head commit (Gitea only): the
    /// review is recorded against it server-side, and is refused
    /// when the head has moved. Best-effort: the head is read
    /// just before the review posts, so a push landing between
    /// the read and the post is not caught. Refused on an OBS ref.
    #[arg(long)]
    commit: Option<String>,
    /// Act on the review asked of this user (OBS only).
    #[arg(long)]
    user: Option<String>,
    /// Act on the review asked of this group (OBS only).
    #[arg(long)]
    group: Option<String>,
    /// Act on the review asked of this project (OBS only).
    #[arg(long)]
    project: Option<String>,
    /// Act on the review asked of this package (OBS only; needs
    /// its project).
    #[arg(long)]
    package: Option<String>,
}

/// Arguments for `pull-request comment`.
#[derive(Debug, Args)]
pub struct CommentArgs {
    /// The pull-request handle: `obs:<id>` or
    /// `gitea:<owner>/<repo>#<number>`.
    reference: String,
    /// The comment text. Values starting with `-` are taken
    /// literally: the body may open with a `- ` bullet.
    #[arg(
        long = "comment",
        alias = "body",
        value_name = "COMMENT",
        allow_hyphen_values = true
    )]
    body: String,
    /// The comment being replied to, when this is a reply (OBS
    /// only; refused on a Gitea ref).
    #[arg(long)]
    parent: Option<String>,
}

/// Arguments for `pull-request edit`.
#[derive(Debug, Args)]
pub struct EditArgs {
    /// The pull-request handle: `gitea:<owner>/<repo>#<number>`.
    /// An OBS handle is refused: an OBS submit request has no
    /// title or body to edit.
    reference: String,
    /// The new title. Values starting with `-` are taken
    /// literally. At least one of `--title` and `--body` is
    /// required.
    #[arg(long, allow_hyphen_values = true)]
    title: Option<String>,
    /// The new body. Values starting with `-` are taken
    /// literally: the body may open with a `- ` bullet. An empty
    /// body clears the pull request's body. At least one of
    /// `--title` and `--body` is required.
    #[arg(long, allow_hyphen_values = true)]
    body: Option<String>,
}

/// Arguments for `pull-request pr-build-status`.
#[derive(Debug, Args)]
pub struct PrBuildStatusArgs {
    /// The pull-request handle: `gitea:<owner>/<repo>#<number>`.
    /// An OBS handle is refused: the staging read is a Gitea
    /// pull-request read.
    reference: String,
    /// Deadline in seconds: the wait fails with a timeout past
    /// it while the verdict is PENDING. Zero judges once and
    /// returns the outcome even when it is PENDING.
    #[arg(long, default_value_t = 0)]
    deadline_secs: u64,
}

/// Arguments for `pull-request request-review`.
#[derive(Debug, Args)]
pub struct RequestReviewArgs {
    /// The pull-request handle: `obs:<id>` or
    /// `gitea:<owner>/<repo>#<number>`.
    reference: String,
    /// The reviewers to ask, repeatable; `@team` names a team
    /// (Gitea only).
    #[arg(long)]
    reviewer: Vec<String>,
    /// The reason the review is asked for (OBS only; the
    /// Gitea ask carries no comment). Required on OBS: a
    /// missing or empty reason is refused. Values starting
    /// with `-` are taken literally: a reason may open with
    /// a `- ` bullet.
    #[arg(long, allow_hyphen_values = true)]
    comment: Option<String>,
}

/// Arguments for `pull-request cancel-review-request`.
#[derive(Debug, Args)]
pub struct CancelArgs {
    /// The pull-request handle: `obs:<id>` or
    /// `gitea:<owner>/<repo>#<number>`.
    reference: String,
    /// The reviewers to cancel, repeatable; `@team` names a team.
    #[arg(long)]
    reviewer: Vec<String>,
    /// Cancel every pending review request.
    #[arg(long)]
    all: bool,
    /// With `--all`, leave these reviewers out; `@team` names a
    /// team.
    #[arg(long)]
    exclude: Vec<String>,
}

/// Arguments for `pull-request merge`.
#[derive(Debug, Args)]
pub struct MergeArgs {
    /// The pull-request handle: `obs:<id>` or
    /// `gitea:<owner>/<repo>#<number>`.
    reference: String,
    /// The message left with the merge. Values starting with `-`
    /// are taken literally: a message may open with a `- ` bullet.
    #[arg(
        long = "comment",
        alias = "message",
        value_name = "COMMENT",
        allow_hyphen_values = true
    )]
    message: Option<String>,
    /// The changes entry for the forwarded request, overriding
    /// the original description on the OBS arm and the pull
    /// request's text on the Gitea arm. Values starting with
    /// `-` are taken literally: an entry may open with a `- `
    /// bullet.
    #[arg(short = 'm', long = "forward-message", allow_hyphen_values = true)]
    forward_message: Option<String>,
    /// Allow this new hard dependency to be missing from Factory
    /// on the forward: repeatable, one dep name per flag. The
    /// forward files the same new-dep check as `request file`, so
    /// a false refusal there needs the same override.
    #[arg(long)]
    allow_missing_factory_dep: Vec<String>,
    /// The Gitea merge style (Gitea only; refused on an OBS ref).
    #[arg(long, value_parser = ["merge", "rebase", "rebase-merge", "squash", "fast-forward-only"])]
    method: Option<String>,
    /// Accept past open reviews (OBS only; refused on a Gitea ref).
    #[arg(long)]
    force: bool,
    /// Do not forward the pull request after merging it: by
    /// default a merged Gitea pull request is forwarded to its
    /// link parent. (Gitea only; refused on an OBS ref.)
    #[arg(long)]
    no_forward: bool,
}

/// Arguments shared by `pull-request decline` and `pull-request
/// withdraw`.
#[derive(Debug, Args)]
pub struct LevelCommentArgs {
    /// The pull-request handle: `obs:<id>` or
    /// `gitea:<owner>/<repo>#<number>`.
    reference: String,
    /// The reason for the decline or withdrawal. Values starting
    /// with `-` are taken literally: a message may open with a
    /// `- ` bullet.
    #[arg(
        long = "comment",
        alias = "message",
        value_name = "COMMENT",
        allow_hyphen_values = true
    )]
    message: Option<String>,
}

/// Arguments for `pull-request search`.
#[derive(Debug, Args)]
pub struct SearchArgs {
    /// Only this backend (`obs` or `gitea`). With no backend both
    /// arms run, OBS first then Gitea.
    #[arg(long, value_parser = ["obs", "gitea"])]
    backend: Option<String>,
    /// Only pull requests in these unified states. With none given
    /// each arm applies its own default (new/review/declined on
    /// OBS, open on Gitea). A state an arm in scope cannot produce
    /// is refused: `closed` is never produced by OBS, and no Gitea
    /// pull request can ever be `declined`, `withdrawn`,
    /// `superseded`, or `deleted` — scope the search with
    /// `--backend` to use those.
    #[arg(long, value_parser = [
        "open", "merged", "declined", "withdrawn", "closed", "superseded", "deleted",
    ])]
    state: Vec<String>,
    /// Only pull requests by this author.
    #[arg(long)]
    creator: Option<String>,
    /// Only pull requests with review requested of this login.
    /// On Gitea, only the token owner's login: the server filters
    /// review requests for the authenticated user only. On OBS, an
    /// open review addressed to the login.
    #[arg(long)]
    reviewer: Option<String>,
    /// Only pull requests in this Gitea repo (`owner/repo`).
    /// Requires `--backend gitea`.
    #[arg(long)]
    repo: Option<String>,
}

pub fn run_pull_request(
    command: PullRequestCommand,
    debug: &Debug,
    live: bool,
    instance: Option<&str>,
) -> Result<(Value, String), GeectlError> {
    match command {
        PullRequestCommand::Show { reference } => {
            // The handle is parsed before any credential
            // resolution, so an invalid handle fails as
            // InvalidInput whether or not credentials are
            // configured (the request group's search arm validates
            // its filters this way).
            let reference: PullRequestRef = reference.parse()?;
            match &reference {
                PullRequestRef::Obs(_) => with_obs(debug, false, instance, |obs| {
                    show_with(&PullRequestClient::new(Some(obs), None), &reference)
                }),
                PullRequestRef::Gitea { .. } => with_gitea(debug, true, instance, |gitea| {
                    show_with(&PullRequestClient::new(None, Some(gitea)), &reference)
                }),
            }
        }
        PullRequestCommand::Diff { reference, xml } => {
            // The handle is parsed before any credential
            // resolution, so an invalid handle fails as
            // InvalidInput whether or not credentials are
            // configured; the --xml refusal on a Gitea ref is
            // decided the same way.
            let reference: PullRequestRef = reference.parse()?;
            if xml {
                if let PullRequestRef::Gitea { .. } = &reference {
                    return Err(GeectlError::new(
                        ErrorKind::UnsupportedFlagForBackend,
                        "--xml does not apply to a Gitea pull request: a Gitea pull request has no request XML",
                    ));
                }
            }
            match &reference {
                PullRequestRef::Obs(_) => with_obs(debug, false, instance, |obs| {
                    diff_with(&PullRequestClient::new(Some(obs), None), &reference, xml)
                }),
                PullRequestRef::Gitea { .. } => with_gitea(debug, true, instance, |gitea| {
                    diff_with(&PullRequestClient::new(None, Some(gitea)), &reference, xml)
                }),
            }
        }
        PullRequestCommand::Approve(args) => review_act_with(
            args,
            debug,
            live,
            instance,
            "approve",
            "approved",
            |client, reference, target, message, commit, dry_run| {
                client.approve(reference, target, message, commit, dry_run)
            },
        ),
        PullRequestCommand::RequestChanges(args) => review_act_with(
            args,
            debug,
            live,
            instance,
            "request changes on",
            "requested changes on",
            |client, reference, target, message, commit, dry_run| {
                client.request_changes(reference, target, message, commit, dry_run)
            },
        ),
        PullRequestCommand::Comment(args) => {
            let reference: PullRequestRef = args.reference.parse()?;
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            match &reference {
                PullRequestRef::Obs(_) => with_obs(debug, !live, instance, |obs| {
                    let client = PullRequestClient::new(Some(obs), None);
                    let comment =
                        client.comment(&reference, &args.body, args.parent.as_deref(), &dry_run)?;
                    Ok((
                        comment_payload(&reference, &comment, &dry_run)?,
                        comment_text(&reference, &comment, &args.body, &dry_run),
                    ))
                }),
                PullRequestRef::Gitea { .. } => with_gitea(debug, live, instance, |gitea| {
                    let client = PullRequestClient::new(None, Some(gitea));
                    let comment =
                        client.comment(&reference, &args.body, args.parent.as_deref(), &dry_run)?;
                    Ok((
                        comment_payload(&reference, &comment, &dry_run)?,
                        comment_text(&reference, &comment, &args.body, &dry_run),
                    ))
                }),
            }
        }
        PullRequestCommand::Edit(args) => {
            // The OBS ref is refused before any credential
            // resolution, so the refusal is reachable without
            // credentials — the library refuses again, as
            // enforcement.
            let reference: PullRequestRef = args.reference.parse()?;
            if let PullRequestRef::Obs(id) = &reference {
                return Err(GeectlError::new(
                    ErrorKind::UnsupportedFlagForBackend,
                    format!(
                        "edit changes the title and body of a Gitea pull request; {id} is an OBS submit request"
                    ),
                ));
            }
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            with_gitea(debug, live, instance, |gitea| {
                let client = PullRequestClient::new(None, Some(gitea));
                let pr = client.edit(
                    &reference,
                    args.title.as_deref(),
                    args.body.as_deref(),
                    &dry_run,
                )?;
                Ok((
                    edit_payload(&reference, &pr, &dry_run)?,
                    edit_text(&reference, &args.title, &args.body, &dry_run),
                ))
            })
        }
        PullRequestCommand::Comments { reference } => {
            let reference: PullRequestRef = reference.parse()?;
            match &reference {
                PullRequestRef::Obs(_) => with_obs(debug, false, instance, |obs| {
                    let client = PullRequestClient::new(Some(obs), None);
                    let comments = client.comments(&reference)?;
                    Ok((
                        comments_payload(&reference, &comments)?,
                        comments_text(&reference, &comments),
                    ))
                }),
                PullRequestRef::Gitea { .. } => with_gitea(debug, true, instance, |gitea| {
                    let client = PullRequestClient::new(None, Some(gitea));
                    let comments = client.comments(&reference)?;
                    Ok((
                        comments_payload(&reference, &comments)?,
                        comments_text(&reference, &comments),
                    ))
                }),
            }
        }
        PullRequestCommand::PrBuildStatus(args) => {
            let reference: PullRequestRef = args.reference.parse()?;
            refuse_obs_ref(&reference, "pr-build-status")?;
            with_both(debug, instance, |obs, gitea| {
                let client = PullRequestClient::new(Some(obs), Some(gitea));
                let status = client.build_status(
                    &reference,
                    &VerdictScope::default(),
                    args.deadline_secs,
                )?;
                Ok((
                    build_status_payload(&reference, &status)?,
                    build_status_text(&reference, &status),
                ))
            })
        }
        PullRequestCommand::PrStaging { reference } => {
            let reference: PullRequestRef = reference.parse()?;
            refuse_obs_ref(&reference, "pr-staging")?;
            with_both(debug, instance, |obs, gitea| {
                let client = PullRequestClient::new(Some(obs), Some(gitea));
                let staging = client.staging(&reference)?;
                Ok((
                    staging_payload(&reference, &staging)?,
                    staging_text(&reference, &staging),
                ))
            })
        }
        PullRequestCommand::RequestReview(args) => {
            let reference: PullRequestRef = args.reference.parse()?;
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            match &reference {
                PullRequestRef::Obs(_) => with_obs(debug, !live, instance, |obs| {
                    let client = PullRequestClient::new(Some(obs), None);
                    let outcome = client.request_review(
                        &reference,
                        &args.reviewer,
                        args.comment.as_deref(),
                        &dry_run,
                    )?;
                    Ok((
                        request_review_payload(&reference, &outcome, &dry_run)?,
                        request_review_text(&reference, &args.reviewer, &outcome, &dry_run),
                    ))
                }),
                PullRequestRef::Gitea { .. } => with_gitea(debug, live, instance, |gitea| {
                    let client = PullRequestClient::new(None, Some(gitea));
                    let outcome = client.request_review(
                        &reference,
                        &args.reviewer,
                        args.comment.as_deref(),
                        &dry_run,
                    )?;
                    Ok((
                        request_review_payload(&reference, &outcome, &dry_run)?,
                        request_review_text(&reference, &args.reviewer, &outcome, &dry_run),
                    ))
                }),
            }
        }
        PullRequestCommand::CancelReviewRequest(args) => {
            let reference: PullRequestRef = args.reference.parse()?;
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            match &reference {
                PullRequestRef::Obs(_) => with_obs(debug, !live, instance, |obs| {
                    let client = PullRequestClient::new(Some(obs), None);
                    let cancelled = client.cancel_review_request(
                        &reference,
                        &args.reviewer,
                        args.all,
                        &args.exclude,
                        &dry_run,
                    )?;
                    Ok((
                        cancel_payload(&reference, &cancelled, &dry_run)?,
                        cancel_text(&reference, &args.reviewer, args.all, &cancelled, &dry_run),
                    ))
                }),
                PullRequestRef::Gitea { .. } => with_gitea(debug, live, instance, |gitea| {
                    let client = PullRequestClient::new(None, Some(gitea));
                    let cancelled = client.cancel_review_request(
                        &reference,
                        &args.reviewer,
                        args.all,
                        &args.exclude,
                        &dry_run,
                    )?;
                    Ok((
                        cancel_payload(&reference, &cancelled, &dry_run)?,
                        cancel_text(&reference, &args.reviewer, args.all, &cancelled, &dry_run),
                    ))
                }),
            }
        }
        PullRequestCommand::Merge(args) => {
            let method = match &args.method {
                Some(method) => Some(method.parse::<GiteaMergeMethod>()?),
                None => None,
            };
            let message = args.message.as_deref();
            let forward_message = args.forward_message.as_deref();
            // Backend-only options are refused before any
            // credential resolution, so the refusal is reachable
            // without credentials — the library refuses again, as
            // enforcement. `review_target` validates the same way.
            let reference: PullRequestRef = args.reference.parse()?;
            match &reference {
                PullRequestRef::Obs(_) => {
                    if let Some(method) = method {
                        return Err(GeectlError::new(
                            ErrorKind::UnsupportedFlagForBackend,
                            format!(
                                "--method {} does not apply to an OBS submit request: OBS has no merge style",
                                method.as_str()
                            ),
                        ));
                    }
                    if args.no_forward {
                        return Err(GeectlError::new(
                            ErrorKind::UnsupportedFlagForBackend,
                            "--no-forward does not apply to an OBS submit request: the merge always forwards after accepting",
                        ));
                    }
                }
                PullRequestRef::Gitea { .. } => {
                    if args.force {
                        return Err(GeectlError::new(
                            ErrorKind::UnsupportedFlagForBackend,
                            "--force does not apply to a Gitea pull request: the merge API takes no force flag",
                        ));
                    }
                }
            }
            // The OBS arm merges with the accept-coupled forward:
            // the merge accepts and forwards after accepting, and
            // a refused forward is reported with the accepted
            // request standing. The Gitea arm validates the
            // forward before merging, then forwards the merged
            // pull request to its link parent, unless
            // `--no-forward` is given.
            match &reference {
                PullRequestRef::Obs(id) => merge_obs(
                    debug,
                    *id,
                    message,
                    args.force,
                    forward_message,
                    &args.allow_missing_factory_dep,
                    live,
                    instance,
                ),
                PullRequestRef::Gitea { .. } => merge_gitea(
                    debug,
                    &args.reference,
                    message,
                    method,
                    args.no_forward,
                    forward_message,
                    &args.allow_missing_factory_dep,
                    live,
                    instance,
                ),
            }
        }
        PullRequestCommand::Decline(args) => {
            let message = args.message.as_deref();
            level_act_with(
                args.reference,
                debug,
                live,
                instance,
                "decline",
                "declined",
                message,
                |client, reference, dry_run| client.decline(reference, message, dry_run),
            )
        }
        PullRequestCommand::Withdraw(args) => {
            let message = args.message.as_deref();
            level_act_with(
                args.reference,
                debug,
                live,
                instance,
                "withdraw",
                "withdrew",
                message,
                |client, reference, dry_run| client.withdraw(reference, message, dry_run),
            )
        }
        PullRequestCommand::Reopen { reference } => level_act_with(
            reference,
            debug,
            live,
            instance,
            "reopen",
            "reopened",
            None,
            |client, reference, dry_run| client.reopen(reference, dry_run),
        ),
        PullRequestCommand::Submit(args) => submit(args, debug, live, instance),
        PullRequestCommand::Cleanup => cleanup(debug, live, instance),
        PullRequestCommand::Search(args) => {
            // The filters are parsed and validated before any
            // credential resolution, like the handle above.
            let backend = match &args.backend {
                Some(backend) => Some(backend.parse::<PullRequestBackend>()?),
                None => None,
            };
            let mut states = Vec::new();
            for state in &args.state {
                states.push(state.parse::<PullRequestStatus>()?);
            }
            let repo = match &args.repo {
                Some(repo) => Some(parse_gitea_repo(repo)?),
                None => None,
            };
            let query = PullRequestSearch {
                backend,
                states,
                creator: args.creator.clone(),
                reviewer: args.reviewer.clone(),
                repo,
            };
            query.validate()?;
            let backend_values: Vec<String> = args.backend.clone().into_iter().collect();
            let creator_values: Vec<String> = args.creator.clone().into_iter().collect();
            let reviewer_values: Vec<String> = args.reviewer.clone().into_iter().collect();
            let repo_values: Vec<String> = args.repo.clone().into_iter().collect();
            let coordinates = search_coordinates(&[
                ("backend", &backend_values),
                ("state", &args.state),
                ("creator", &creator_values),
                ("reviewer", &reviewer_values),
                ("repo", &repo_values),
            ]);
            match query.backend {
                Some(PullRequestBackend::Obs) => with_obs(debug, false, instance, |obs| {
                    search_with(
                        &PullRequestClient::new(Some(obs), None),
                        &query,
                        &coordinates,
                    )
                }),
                Some(PullRequestBackend::Gitea) => with_gitea(debug, true, instance, |gitea| {
                    search_with(
                        &PullRequestClient::new(None, Some(gitea)),
                        &query,
                        &coordinates,
                    )
                }),
                None => {
                    // Each arm builds lazily: an arm without
                    // credentials is skipped and the search runs
                    // on the other arm, instead of failing the
                    // whole search on the missing one. With
                    // neither arm the library fails closed naming
                    // the missing credentials. The skipped arms
                    // come back in the search result, so the
                    // payload names the arm it did not read.
                    let obs_http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
                    let gitea_http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
                    let obs = try_obs_client(&obs_http, debug, instance)?;
                    let gitea = try_gitea_client(&gitea_http, debug, instance)?;
                    search_with(
                        &PullRequestClient::new(obs.as_ref(), gitea.as_ref()),
                        &query,
                        &coordinates,
                    )
                }
            }
        }
    }
}

/// Build the OBS client from the effective config and the
/// environment credentials for the configured base URL (resolved
/// for the URL from its instance alias — see
/// `auth::resolve_for_call`), wiring the debug sink through. The
/// client borrows the transport, so both live in this scope and
/// the caller runs inside it. Credentials resolve through the
/// shared absent-vs-misconfigured gate
/// (`cli_arms::resolve_obs_for_plan`): a call that discards its
/// credentials (`plan`) resolves none when nothing is configured
/// for any scope at all, so a dry-run plan prints without them.
/// A half-configured, conflicting, or malformed set fails fast
/// here with a `ConfigError`, and a flagged instance with nothing
/// configured fails closed. A filing passes `false`: it verifies
/// the devel record for every target against the Factory package
/// meta, so a dry-run plan needs credentials like a live filing
/// does.
fn with_obs<T>(
    debug: &Debug,
    plan: bool,
    instance: Option<&str>,
    f: impl FnOnce(&ObsClient) -> Result<T, GeectlError>,
) -> Result<T, GeectlError> {
    let http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
    let client = obs_client_from(&http, debug, plan, instance)?;
    f(&client)
}

/// The OBS client build behind `with_obs`: the configured base
/// URL and its environment credentials, resolved through the one
/// mode-independent rule (see `auth::resolve_for_call`) and the
/// shared absent-vs-misconfigured gate
/// (`cli_arms::resolve_obs_for_plan`). `plan` is the call site's
/// predicate: true when the call discards its credentials and a
/// dry-run plan prints without them, false when the call needs
/// credentials like a live filing does. Half-set or malformed
/// still fails fast — only no credential configured anywhere
/// resolves to none.
fn obs_client_from<'a>(
    http: &'a UreqClient,
    debug: &Debug,
    plan: bool,
    instance: Option<&str>,
) -> Result<ObsClient<'a>, GeectlError> {
    let (base, credentials) = crate::cli_arms::resolve_obs_for_plan(plan, instance)?;
    Ok(ObsClient::with_base_and_credentials(http, &base, credentials)?.with_debug(debug.clone()))
}

/// The OBS client for a Gitea merge's forward, or `None` when
/// no OBS credentials are configured: the merge's own arm is
/// Gitea, so the OBS client only verifies the forward. The
/// library skips the forward preflight in dry-run without one
/// and fails closed live, so the absence is carried, not papered
/// over with a credential-less client. Only
/// `Credentials::None` reads as absent: a credential resolution
/// error still fails the merge, even in dry-run — a broken
/// credential file is not an unconfigured arm.
fn merge_obs_client<'a>(
    http: &'a UreqClient,
    debug: &Debug,
    instance: Option<&str>,
) -> Result<Option<ObsClient<'a>>, GeectlError> {
    let (base, _instances, resolve) = crate::cli_arms::obs_base_and_credentials(instance)?;
    let credentials = resolve?;
    if matches!(credentials, Credentials::None) {
        return Ok(None);
    }
    Ok(Some(
        ObsClient::with_base_and_credentials(http, &base, credentials)?.with_debug(debug.clone()),
    ))
}

/// Build the OBS client for an unscoped search, or `None` when
/// its credentials are not configured: the arm is skipped and
/// the search runs on the other arm. A resolution failure is
/// not "not configured" and still fails the search. With an
/// explicit `--instance` the skip does not apply: the flagged
/// account is the one asked for, so its client builds as usual
/// (with `Credentials::None` when the account has none, and the
/// library fails closed on the arm).
fn try_obs_client<'a>(
    http: &'a UreqClient,
    debug: &Debug,
    instance: Option<&str>,
) -> Result<Option<ObsClient<'a>>, GeectlError> {
    let (base, _instances, resolve) = crate::cli_arms::obs_base_and_credentials(instance)?;
    let credentials = resolve?;
    if instance.is_none() && matches!(credentials, Credentials::None) {
        return Ok(None);
    }
    Ok(Some(
        ObsClient::with_base_and_credentials(http, &base, credentials)?.with_debug(debug.clone()),
    ))
}

/// Build the Gitea client for an unscoped search, or `None`
/// when no token is configured: the arm is skipped and the
/// search runs on the other arm. The resolution is the shared
/// `crate::cli_arms::gitea_base_and_credentials`, without the
/// build that fails closed on `Credentials::None`. A resolution
/// failure is not "not configured" and still fails the search;
/// with an explicit `--instance` the skip does not apply.
fn try_gitea_client<'a>(
    http: &'a UreqClient,
    debug: &Debug,
    instance: Option<&str>,
) -> Result<Option<GiteaClient<'a>>, GeectlError> {
    let (base, _instances, resolve) = crate::cli_arms::gitea_base_and_credentials(instance)?;
    let credentials = resolve?;
    if instance.is_none() && matches!(credentials, Credentials::None) {
        return Ok(None);
    }
    Ok(Some(
        GiteaClient::with_base(http, &base, credentials)
            .map(|client| client.with_debug(debug.clone()))?,
    ))
}

/// Why an unscoped search skipped an arm, for the payload and
/// the text note: the arm had no credentials configured. The
/// wording lives once in `crate::cli_arms::Arm`, shared with the
/// `person` search, so the two `skipped` payloads cannot drift.
fn skipped_arm_reason(backend: PullRequestBackend) -> &'static str {
    crate::cli_arms::Arm::from(backend).skipped_reason()
}

/// Run `f` with a `GiteaClient` for the configured instance. The
/// client borrows the transport, so both live in this scope and
/// the caller runs inside it.
fn with_gitea<T>(
    debug: &Debug,
    live: bool,
    instance: Option<&str>,
    f: impl FnOnce(&GiteaClient) -> Result<T, GeectlError>,
) -> Result<T, GeectlError> {
    let http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
    let client = crate::cli_gitea::gitea_client(&http, debug, instance, live)?;
    f(&client)
}

/// Refuse an OBS handle for a Gitea-only staging read before
/// any credential resolution, so the refusal is reachable
/// without credentials — the library refuses again, as
/// enforcement.
fn refuse_obs_ref(reference: &PullRequestRef, verb: &str) -> Result<(), GeectlError> {
    if let PullRequestRef::Obs(id) = reference {
        return Err(GeectlError::new(
            ErrorKind::UnsupportedFlagForBackend,
            format!("{verb} reads a Gitea pull request; {id} is an OBS submit request"),
        ));
    }
    Ok(())
}

/// Run `f` with both arms' clients: the staging reads resolve
/// the coordinates on the Gitea arm and read the build on the
/// OBS arm. Both arms need credentials — reads are always live.
fn with_both<T>(
    debug: &Debug,
    instance: Option<&str>,
    f: impl FnOnce(&ObsClient, &GiteaClient) -> Result<T, GeectlError>,
) -> Result<T, GeectlError> {
    let http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
    let obs = obs_client_from(&http, debug, false, instance)?;
    let gitea = crate::cli_gitea::gitea_client(&http, debug, instance, true)?;
    f(&obs, &gitea)
}

/// File a submission from the working copy in the current
/// directory. The checkout opens first (a local read, no
/// credentials), and the filing goes through the library's
/// `submit_from_checkout`, which resolves the arm from the
/// checkout backend. The flags are validated before any
/// credential resolution — like the other arms validate their
/// handles and targets first — by building the target once
/// here; the library rebuilds it when it files.
/// `--instance` selects the account on both arms: the OBS instance
/// on the OBS arm, the Gitea token on the Gitea arm; the Gitea host
/// stays the configured one.
fn submit(
    args: SubmitArgs,
    debug: &Debug,
    live: bool,
    instance: Option<&str>,
) -> Result<(Value, String), GeectlError> {
    let dry_run = DryRun::new(!live).with_debug(debug.clone());
    let filing = submit_filing(&args);
    // With --repo, --head and --base all given, the flags name
    // everything the Gitea filing needs, so submit files from
    // the flags alone and never opens a working copy: a plain
    // git clone files a pull request. With any of them missing,
    // the checkout supplies the rest, and a directory without a
    // geectl checkout record is refused as before.
    if submit_has_complete_git_flags(&filing) {
        return submit_git_from_flags(&filing, debug, live, instance, &dry_run);
    }
    let wc = if live {
        working_copy::open(&current_dir()?)
    } else {
        working_copy::open_read(&current_dir()?)
    }?;
    match wc.backend {
        Backend::Obs => {
            // The flags are validated before any credential
            // resolution, so an invalid flag fails as InvalidInput
            // without credentials and without a network read. The
            // target is rebuilt inside `submit_from_checkout`;
            // this call only validates.
            let _ = crate::pull_request::obs_submit_target(&wc, &filing)?;
            // The freshness check's expected head resolves lazily,
            // live-only, after the source is found git-backed (meta
            // `<scmsync>` or `_scmsync.obsinfo` fallback): a dry-run
            // plan reads nothing, so no resolver is wired there;
            // live, the filing path resolves the head through the
            // resolver, so a malformed `gitea_url` / instance config
            // never fails an OBS-native filing that never reaches
            // Gitea.
            let gitea_http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
            let resolve_scm_head =
                GiteaClient::scm_head_resolver(&gitea_http, instance, debug.clone());
            // The filing path verifies the devel record for every
            // target — Factory or devel — against the Factory package
            // meta, so a dry-run plan needs credentials like a live
            // filing does: the credential-less plan exception no longer
            // applies to any filing.
            with_obs(debug, false, instance, |obs| {
                let client = PullRequestClient::new(Some(obs), None)
                    .with_debug(debug.clone())
                    .with_scm_head_resolver(if live { Some(&resolve_scm_head) } else { None });
                let outcome = client.submit_from_checkout(&wc, &filing, None, None, &dry_run)?;
                record_submitted_request(&wc.root, &outcome.submitted);
                Ok((
                    submit_payload(&outcome.submitted, &dry_run)?,
                    submit_text(&outcome.target, &outcome.submitted, &dry_run),
                ))
            })
        }
        Backend::Git => {
            let (base, instances) = gitea_instance()?;
            // The base validates before any credential is resolved:
            // a configured base with a path is the base's own error,
            // not a misleading "no token configured".
            validate_gitea_base(&base)?;
            // The flags are validated before any credential
            // resolution, as on the OBS arm: the target build's
            // first phase validates the flags and the origin host
            // against the base. The parts are rebuilt inside
            // `submit_from_checkout`; this call only validates.
            let _ = crate::pull_request::git_submit_parts(Some(&wc), &filing, &base)?;
            // The token is resolved once, alias-aware, and shared
            // by the API client and the pre-filing fetch, so the
            // two can never disagree (a plain-vars client against
            // an alias-vars fetch, or the reverse). The fetch runs
            // only live; in dry-run the token serves the client
            // alone, and with none configured the plan builds the
            // planning client instead — the same rule as the OBS
            // arm's dry-run plan, which prints without
            // credentials. A half-configured or malformed token
            // fails here, in dry-run too.
            let token = gitea_token_for(&base, &instances, instance, live)?;
            let http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
            let gitea = match &token {
                Some(token) => GiteaClient::with_base(
                    &http,
                    &base,
                    Credentials::Bearer {
                        token: token.clone(),
                    },
                ),
                None => GiteaClient::with_base_planning(&http, &base),
            }?
            .with_debug(debug.clone());
            // The SSH key rides along when one is configured, so
            // a submit from an SSH-origin checkout authenticates
            // with it; a misconfigured key fails closed here, like
            // the token does. Live only: the fetch runs live, so a
            // dry-run plan must not fail on a key it never uses.
            let ssh_key = if live {
                crate::cli_working_copy::gitea_ssh_key_path(instance, &instances)?
            } else {
                None
            };
            let client = PullRequestClient::new(None, Some(&gitea)).with_debug(debug.clone());
            let outcome = client.submit_from_checkout(
                &wc,
                &filing,
                token.as_deref(),
                ssh_key.as_deref(),
                &dry_run,
            )?;
            record_submitted_pull_request(&wc.root, &outcome.submitted);
            Ok((
                submit_payload(&outcome.submitted, &dry_run)?,
                submit_text(&outcome.target, &outcome.submitted, &dry_run),
            ))
        }
    }
}

/// Whether the filing names the whole Gitea target: `--repo`,
/// `--head` and `--base` all given. Only then does submit file
/// from the flags alone, with no working copy.
fn submit_has_complete_git_flags(filing: &SubmitFiling) -> bool {
    filing.repo.is_some() && filing.head.is_some() && filing.base.is_some()
}

/// Open a Gitea pull request from the flags alone, with no
/// working copy: the `--repo`/`--head`/`--base` filing, planned
/// or filed like the checkout path's Git arm but without the
/// checkout — no origin fetch, no SSH key (nothing fetches),
/// and no submitted-PR record (there is no checkout record to
/// write it to). The flags are validated before any credential
/// resolution, as on the checkout path.
fn submit_git_from_flags(
    filing: &SubmitFiling,
    debug: &Debug,
    live: bool,
    instance: Option<&str>,
    dry_run: &DryRun,
) -> Result<(Value, String), GeectlError> {
    let (base, instances) = gitea_instance()?;
    // The base validates before any credential is resolved:
    // a configured base with a path is the base's own error,
    // not a misleading "no token configured".
    validate_gitea_base(&base)?;
    // The flags are validated before any credential resolution,
    // as on the checkout path: the target build's first phase
    // validates the flags and the origin host against the base.
    // The parts are rebuilt inside `submit_git_from_flags`;
    // this call only validates — including the bare-head refusal,
    // so a live filing with a bare head and no token reports the
    // bare head, not the missing token.
    let _ = crate::pull_request::git_submit_parts(None, filing, &base)?;
    // The token serves the client alone: there is no fetch, so
    // no SSH key rides along. In dry-run, with none configured,
    // the plan builds the planning client instead — the same
    // rule as the checkout path's dry-run plan, which prints
    // without credentials. A half-configured or malformed token
    // fails here, in dry-run too.
    let token = gitea_token_for(&base, &instances, instance, live)?;
    let http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
    let gitea = match &token {
        Some(token) => GiteaClient::with_base(
            &http,
            &base,
            Credentials::Bearer {
                token: token.clone(),
            },
        ),
        None => GiteaClient::with_base_planning(&http, &base),
    }?
    .with_debug(debug.clone());
    let client = PullRequestClient::new(None, Some(&gitea)).with_debug(debug.clone());
    let outcome = client.submit_git_from_flags(filing, dry_run)?;
    Ok((
        submit_payload(&outcome.submitted, dry_run)?,
        submit_text(&outcome.target, &outcome.submitted, dry_run),
    ))
}

/// The submit flags as the backend-neutral filing the library
/// files from the checkout: the same fields, without the CLI
/// parsing around them.
fn submit_filing(args: &SubmitArgs) -> SubmitFiling {
    SubmitFiling {
        target_project: args.target_project.clone(),
        target_package: args.target_package.clone(),
        description: args.description.clone(),
        changes_entry: args.changes_entry.clone(),
        cve: args.cve.clone(),
        without_cleanup: args.without_cleanup,
        allow_missing_factory_deps: args.allow_missing_factory_dep.clone(),
        repo: args.repo.clone(),
        head: args.head.clone(),
        base: args.base.clone(),
        title: args.title.clone(),
        body: args.body.clone(),
        draft: args.draft,
    }
}

/// The current directory: the checkout root for `submit`, like
/// the working-copy leaves.
fn current_dir() -> Result<std::path::PathBuf, GeectlError> {
    std::env::current_dir().map_err(|e| {
        GeectlError::new(
            ErrorKind::InternalError,
            format!("failed to read the current directory: {e}"),
        )
    })
}

/// The configured Gitea instance URL and the config file's
/// `[instances]` table, for the alias-aware token resolution.
/// Config only — no credentials are read here, so the target build
/// (flag validation, origin-host check) can run before any
/// credential resolution. The base is the effective Gitea URL, not
/// the flagged alias's URL: the submit arm is dual-backend like
/// the working-copy leaves — the alias URL names the OBS host,
/// while the checkout's origin lives on the Gitea host — so the
/// alias URL as the base would fail the origin-host check and
/// withhold the token and key from the real origin. The flag still
/// selects the alias's token variables (see `gitea_token_for`).
fn gitea_instance() -> Result<(String, Vec<(String, String)>), GeectlError> {
    let path = config::config_path()?;
    let file_config = config::load_config_at(&path)?;
    let base = config::gitea_base_url(&file_config)?;
    Ok((base, file_config.instances))
}

/// The Gitea token for `base`: with `--instance`, strictly the
/// flagged alias's variables (see `resolve_gitea_for_instance`) —
/// the flag selects the account the filing authenticates as; the
/// host stays `base`. Without it, alias-aware by URL: the matching
/// alias's variables from `[instances]` when one matches, else the
/// plain variables (see `resolve_gitea_bearer_for_url`). The one
/// resolution the submit arm shares between its API client and its
/// pre-filing fetch.
/// The Gitea token for the submit: resolved once, alias-aware,
/// for the API client and the pre-filing fetch. Live, a missing
/// token fails closed — the fetch authenticates with it. In
/// dry-run, a missing token resolves to none and the plan builds
/// the planning client instead; a half-configured or malformed
/// token fails here, in dry-run too.
fn gitea_token_for(
    base: &str,
    instances: &[(String, String)],
    instance: Option<&str>,
    live: bool,
) -> Result<Option<String>, GeectlError> {
    // The alias is validated before the dry-run gate below: an
    // unknown alias must fail as unknown-instance even when
    // nothing is configured — otherwise the gate would match
    // first and plan anonymously against a typoed alias.
    if let Some(alias) = instance {
        let _ = crate::auth::url_for_alias(instances, alias)?;
    }
    // A dry run with no token configured for any scope resolves
    // to none before the strict call: the strict call would fail
    // an aliased plan on the absent alias even though the plan
    // needs no token at all. Half-set or malformed still fails
    // fast — only no token configured anywhere resolves to none.
    if !live && !EnvGiteaAuth::gitea_has_any_token(instances)? {
        return Ok(None);
    }
    let credentials = match instance {
        Some(alias) => EnvGiteaAuth::credentials_for_instance(alias, instances)?,
        None => EnvGiteaAuth::credentials_for_url(base, base, instances)?,
    };
    match credentials {
        Credentials::Bearer { token } => Ok(Some(token)),
        Credentials::None if !live => Ok(None),
        _ => Err(GeectlError::new(
            ErrorKind::ConfigError,
            "no Gitea token configured (GEECTL_GITEA_TOKEN or GEECTL_GITEA_TOKEN_FILE)",
        )),
    }
}

/// The review target for an act: `None` when no target flag
/// was given (the review asked of the acting user), else the
/// target the flags name. Built before any credential
/// resolution, so an invalid flag fails as InvalidInput whether
/// or not credentials are configured.
fn review_target(
    user: Option<&str>,
    group: Option<&str>,
    project: Option<&str>,
    package: Option<&str>,
) -> Result<Option<ReviewTarget>, GeectlError> {
    match (user, group, project, package) {
        (None, None, None, None) => Ok(None),
        _ => Ok(Some(ReviewTarget::new(user, group, project, package)?)),
    }
}

/// One review act (`approve` / `request-changes`) through the
/// uniform client: the handle and the target are validated before
/// any credential resolution, like `show`.
#[allow(clippy::too_many_arguments)]
fn review_act_with(
    args: ReviewActArgs,
    debug: &Debug,
    live: bool,
    instance: Option<&str>,
    present: &str,
    past: &str,
    act: impl FnOnce(
        &PullRequestClient,
        &PullRequestRef,
        Option<&ReviewTarget>,
        Option<&str>,
        Option<&str>,
        &DryRun,
    ) -> Result<Option<ReviewOpinion>, GeectlError>,
) -> Result<(Value, String), GeectlError> {
    let reference: PullRequestRef = args.reference.parse()?;
    // A `--commit` pin is Gitea-only (see
    // `PullRequestClient::commit_pin_supported`): refuse it on an
    // OBS ref before any credential resolution, like the merge
    // leaf refuses its backend-only options — the library refuses
    // again, as enforcement.
    if let Some(commit) = args.commit.as_deref() {
        if !PullRequestClient::commit_pin_supported(&reference) {
            return Err(GeectlError::new(
                ErrorKind::UnsupportedFlagForBackend,
                format!(
                    "--commit {commit} does not apply to a submit request: OBS reviews are not pinned to a commit"
                ),
            ));
        }
    }
    let target = review_target(
        args.user.as_deref(),
        args.group.as_deref(),
        args.project.as_deref(),
        args.package.as_deref(),
    )?;
    let dry_run = DryRun::new(!live).with_debug(debug.clone());
    match &reference {
        PullRequestRef::Obs(_) => with_obs(debug, !live, instance, |obs| {
            let client = PullRequestClient::new(Some(obs), None);
            let opinion = act(
                &client,
                &reference,
                target.as_ref(),
                args.message.as_deref(),
                args.commit.as_deref(),
                &dry_run,
            )?;
            Ok((
                review_act_payload(&reference, &opinion, args.commit.as_deref(), &dry_run)?,
                review_act_text(
                    present,
                    past,
                    &reference,
                    &opinion,
                    args.message.as_deref(),
                    args.commit.as_deref(),
                    &dry_run,
                ),
            ))
        }),
        PullRequestRef::Gitea { .. } => with_gitea(debug, live, instance, |gitea| {
            let client = PullRequestClient::new(None, Some(gitea));
            let opinion = act(
                &client,
                &reference,
                target.as_ref(),
                args.message.as_deref(),
                args.commit.as_deref(),
                &dry_run,
            )?;
            Ok((
                review_act_payload(&reference, &opinion, args.commit.as_deref(), &dry_run)?,
                review_act_text(
                    present,
                    past,
                    &reference,
                    &opinion,
                    args.message.as_deref(),
                    args.commit.as_deref(),
                    &dry_run,
                ),
            ))
        }),
    }
}

/// The payload for a review act: the reference, the recorded
/// opinion (`null` in dry-run), and `dry_run`, plus the plan in
/// dry-run, like the request group's act payloads.
fn review_act_payload(
    reference: &PullRequestRef,
    opinion: &Option<ReviewOpinion>,
    commit: Option<&str>,
    dry_run: &DryRun,
) -> Result<Value, GeectlError> {
    let mut payload = json!({
        "reference": reference.to_string(),
        "review": match opinion {
            Some(opinion) => payload_json(opinion)?,
            None => Value::Null,
        },
        "commit": commit,
        "dry_run": dry_run.enabled(),
    });
    add_plan(&mut payload, dry_run);
    Ok(payload)
}

/// The text for a review act: the reference first (the coordinate
/// echo), then the recorded reviewer in live mode, the message
/// when one was given.
fn review_act_text(
    present: &str,
    past: &str,
    reference: &PullRequestRef,
    opinion: &Option<ReviewOpinion>,
    message: Option<&str>,
    commit: Option<&str>,
    dry_run: &DryRun,
) -> String {
    let mut text = match (dry_run.enabled(), opinion) {
        (true, _) => format!("dry-run: would {present} {reference}"),
        (false, Some(opinion)) => format!("{past} {reference} as {}", opinion.reviewer),
        (false, None) => format!("{past} {reference}"),
    };
    if let Some(message) = message {
        if !message.is_empty() {
            text.push_str(&format!(" — {message}"));
        }
    }
    if let Some(commit) = commit {
        text.push_str(&format!(" at {commit}"));
    }
    text
}

/// Merge an OBS submit request: accept it, then forward it to
/// its link parent. The merge stands on its own: once it lands,
/// the request is accepted, and a forward that is refused — or
/// fails any other way — is reported with the work left queued
/// in the devel project. Nothing is declined on a refusal. When
/// no submit action has a link parent, no forward happens. The
/// forwarded `.changes` entry is the original request's
/// description, as with `request accept`, overridable with
/// `-m` / `--forward-message`. The merge, forward, and cleanup all
/// run in the library ([`PullRequestClient::merge_with_forward`]);
/// this leaf renders the outcome.
#[allow(clippy::too_many_arguments)]
fn merge_obs(
    debug: &Debug,
    id: u64,
    message: Option<&str>,
    force: bool,
    forward_message: Option<&str>,
    allow_missing_factory_dep: &[String],
    live: bool,
    instance: Option<&str>,
) -> Result<(Value, String), GeectlError> {
    let dry_run = DryRun::new(!live).with_debug(debug.clone());
    let reference = PullRequestRef::Obs(id);
    with_obs(debug, !live, instance, |obs| {
        let client = PullRequestClient::new(Some(obs), None).with_debug(debug.clone());
        let outcome = client.merge_with_forward(
            &reference,
            &MergeOptions {
                comment: message,
                method: None,
                force,
                forward: true,
                forward_message,
                allow_missing_factory_deps: allow_missing_factory_dep,
            },
            &dry_run,
        )?;
        // The merge renderers take the act outcome from the
        // merge outcome: the status, plus a re-read failure
        // folded in, so a landed merge never reads as failed.
        let act = ActOutcome {
            status: outcome.status,
            reread_error: outcome.reread_error.clone(),
        };
        let mut payload = level_act_payload(&reference, &act, &dry_run)?;
        let mut text = level_act_text("merge", "merged", &reference, &act, message, &dry_run);
        let (cleanup_payload, cleanup_text) = merge_cleanup_render(&reference, &outcome, &dry_run);
        if let Value::Object(map) = &mut payload {
            map.insert("cleanup".to_string(), cleanup_payload);
        }
        if !cleanup_text.is_empty() {
            text.push_str(&format!("; {cleanup_text}"));
        }
        if !live {
            let forward_note = match forward_message {
                Some(entry) => format!(" with changes entry: {entry}"),
                None => String::new(),
            };
            if let Value::Object(map) = &mut payload {
                if let Some(Value::Array(plan)) = map.get_mut("plan") {
                    plan.push(Value::String(format!(
                        "[dry-run] would: forward request {id} after merge{forward_note}"
                    )));
                }
            }
            text.push_str(&format!("; would forward after merge{forward_note}"));
            return Ok((payload, text));
        }
        // Live: the merge landed and the forward ran with it.
        let MergeForwardOutcome::Obs(forward) = &outcome.forward else {
            return Err(GeectlError::new(
                ErrorKind::InternalError,
                format!(
                    "merge_with_forward on {reference} returned no OBS forward outcome: {:?}",
                    outcome.forward
                ),
            ));
        };
        if let Value::Object(map) = &mut payload {
            map.insert(
                "forward".to_string(),
                crate::cli_request::forward_json(forward, &dry_run),
            );
        }
        text.push_str(&format!(
            "; {}",
            crate::cli_request::forward_text(forward, &dry_run)
        ));
        Ok((payload, text))
    })
}

/// Merge a Gitea pull request and forward it to its link parent,
/// unless `--no-forward` is given. Both arms are resolved and
/// validated before the merge lands (see
/// [`PullRequestClient::merge_with_forward`]); a forward refusal
/// after the merge reports the refusal and changes nothing — the
/// merge already landed. After the merge lands, the branch home
/// the pull request came from is cleaned up like the OBS arm's.
/// A cleanup that cannot run is reported, never an error. In
/// dry-run nothing merges, so nothing is forwarded either — the
/// plan notes the forward that would follow the merge.
#[allow(clippy::too_many_arguments)]
fn merge_gitea(
    debug: &Debug,
    reference: &str,
    message: Option<&str>,
    method: Option<GiteaMergeMethod>,
    no_forward: bool,
    forward_message: Option<&str>,
    allow_missing_factory_dep: &[String],
    live: bool,
    instance: Option<&str>,
) -> Result<(Value, String), GeectlError> {
    let dry_run = DryRun::new(!live).with_debug(debug.clone());
    let reference: PullRequestRef = reference.parse()?;
    // The merge's own arm is Gitea; the OBS client only verifies
    // the forward, so it is optional — with no OBS credentials the
    // library skips the forward preflight in dry-run and fails
    // closed live. A credential resolution error still fails the
    // merge before anything runs.
    let http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
    let obs = merge_obs_client(&http, debug, instance)?;
    with_gitea(debug, live, instance, |gitea| {
        let client = PullRequestClient::new(obs.as_ref(), Some(gitea)).with_debug(debug.clone());
        let outcome = client.merge_with_forward(
            &reference,
            &MergeOptions {
                comment: message,
                method,
                force: false,
                forward: !no_forward,
                forward_message,
                allow_missing_factory_deps: allow_missing_factory_dep,
            },
            &dry_run,
        )?;
        // The merge renderers take the act outcome from the
        // merge outcome: the status, plus a re-read failure
        // folded in, so a landed merge never reads as failed.
        let act = ActOutcome {
            status: outcome.status,
            reread_error: outcome.reread_error.clone(),
        };
        let mut payload = level_act_payload(&reference, &act, &dry_run)?;
        let mut text = level_act_text("merge", "merged", &reference, &act, message, &dry_run);
        let (cleanup_payload, cleanup_text) = merge_cleanup_render(&reference, &outcome, &dry_run);
        if let Value::Object(map) = &mut payload {
            map.insert("cleanup".to_string(), cleanup_payload);
        }
        if !cleanup_text.is_empty() {
            text.push_str(&format!("; {cleanup_text}"));
        }
        if no_forward {
            return Ok((payload, text));
        }
        if !live {
            let forward_note = match forward_message {
                Some(entry) => format!(" with changes entry: {entry}"),
                None => String::new(),
            };
            if let Value::Object(map) = &mut payload {
                if let Some(Value::Array(plan)) = map.get_mut("plan") {
                    plan.push(Value::String(format!(
                        "[dry-run] would: forward {reference} after merge{forward_note}"
                    )));
                    if matches!(
                        outcome.forward,
                        MergeForwardOutcome::Planned {
                            preflight_skipped: true
                        }
                    ) {
                        plan.push(Value::String(
                                "[dry-run] note: forward preflight skipped: no OBS credentials, so the forward was not verified".to_string(),
                            ));
                    }
                }
            }
            text.push_str(&format!("; would forward after merge{forward_note}"));
            return Ok((payload, text));
        }
        // Live: the merge landed and the forward ran with it.
        let MergeForwardOutcome::Gitea(action) = &outcome.forward else {
            return Err(GeectlError::new(
                ErrorKind::InternalError,
                format!(
                    "merge_with_forward on {reference} returned no Gitea forward outcome: {:?}",
                    outcome.forward
                ),
            ));
        };
        if let Value::Object(map) = &mut payload {
            map.insert(
                "forward".to_string(),
                json!({
                    "actions": [crate::cli_request::forward_action_json(action, &dry_run)],
                    "dry_run": false,
                }),
            );
        }
        text.push_str(&format!(
            "; {}",
            crate::cli_request::forward_action_text(action, &dry_run)
        ));
        Ok((payload, text))
    })
}

/// Render the merge-time cleanup outcome as payload and text, on
/// either arm: the OBS arm renders through the accept-time
/// cleanup's shape, the Gitea arm through its own, and a cleanup
/// that did not run at all renders the error payload with the
/// one-line text — like the two arms' accept-time cleanups did
/// before the library owned the merge.
fn merge_cleanup_render(
    reference: &PullRequestRef,
    outcome: &MergeOutcome,
    dry_run: &DryRun,
) -> (Value, String) {
    match &outcome.cleanup {
        MergeCleanupOutcome::NotRun { error } => {
            let id = match reference {
                PullRequestRef::Obs(id) => crate::cli_request::request_id_json(&id.to_string()),
                PullRequestRef::Gitea { .. } => Value::String(reference.to_string()),
            };
            (
                json!({
                    "id": id,
                    "dry_run": dry_run.enabled(),
                    "outcomes": [],
                    "error": error,
                }),
                "branch cleanup not run".to_string(),
            )
        }
        MergeCleanupOutcome::Obs(cleanup) => (
            crate::cli_request::accept_cleanup_json(cleanup, dry_run, &outcome.cleanup_plan),
            crate::cli_request::accept_cleanup_text(cleanup, dry_run),
        ),
        MergeCleanupOutcome::Gitea {
            reference,
            outcomes,
        } => (
            merge_gitea_cleanup_json(reference, outcomes, dry_run, &outcome.cleanup_plan),
            merge_gitea_cleanup_text(outcomes, dry_run),
        ),
    }
}

/// The Gitea-arm merge-time cleanup as JSON: the pull-request
/// reference, one outcome for the resolved branch home, and the
/// dry-run plan when dry-running. Mirrors the OBS arm's
/// `accept_cleanup` payload, with the reference in place of the
/// request id.
fn merge_gitea_cleanup_json(
    reference: &str,
    outcomes: &[AcceptCleanupOutcome],
    dry_run: &DryRun,
    plan: &[String],
) -> Value {
    let mut payload = json!({
        "id": reference,
        "dry_run": dry_run.enabled(),
        "outcomes": outcomes
            .iter()
            .map(|outcome| json!({
                "source": format!("{}/{}", outcome.source_project, outcome.source_package),
                "package": crate::cli_request::cleanup_step_json(&outcome.package),
                "project": crate::cli_request::cleanup_step_json(&outcome.project),
            }))
            .collect::<Vec<_>>(),
    });
    crate::cli_request::add_plan_lines(&mut payload, dry_run, plan);
    payload
}

/// The Gitea-arm merge-time cleanup as text: silent when the
/// outcome was a plain no-marker skip — most merges are not branch
/// merges — and when nothing was resolved at all. The payload
/// records every outcome either way.
fn merge_gitea_cleanup_text(outcomes: &[AcceptCleanupOutcome], dry_run: &DryRun) -> String {
    let reportable: Vec<_> = outcomes
        .iter()
        .filter(|outcome| outcome.package.report_in_text())
        .collect();
    if reportable.is_empty() {
        return String::new();
    }
    let mut text = if dry_run.enabled() {
        "dry-run: branch cleanup:".to_string()
    } else {
        "branch cleanup:".to_string()
    };
    for outcome in reportable {
        text.push('\n');
        text.push_str(&crate::cli_request::branch_cleanup_line(
            &outcome.source_project,
            &outcome.source_package,
            &outcome.package,
            &outcome.project,
            dry_run,
        ));
    }
    text
}

/// One pull-request-level act (`merge` / `decline` /
/// `withdraw` / `reopen`) through the uniform client: the handle
/// is validated before any credential resolution, like `show`.
#[allow(clippy::too_many_arguments)]
fn level_act_with(
    reference: String,
    debug: &Debug,
    live: bool,
    instance: Option<&str>,
    present: &str,
    past: &str,
    message: Option<&str>,
    act: impl FnOnce(&PullRequestClient, &PullRequestRef, &DryRun) -> Result<ActOutcome, GeectlError>,
) -> Result<(Value, String), GeectlError> {
    let reference: PullRequestRef = reference.parse()?;
    let dry_run = DryRun::new(!live).with_debug(debug.clone());
    match &reference {
        PullRequestRef::Obs(_) => with_obs(debug, !live, instance, |obs| {
            let client = PullRequestClient::new(Some(obs), None);
            let outcome = act(&client, &reference, &dry_run)?;
            Ok((
                level_act_payload(&reference, &outcome, &dry_run)?,
                level_act_text(present, past, &reference, &outcome, message, &dry_run),
            ))
        }),
        PullRequestRef::Gitea { .. } => with_gitea(debug, live, instance, |gitea| {
            let client = PullRequestClient::new(None, Some(gitea));
            let outcome = act(&client, &reference, &dry_run)?;
            Ok((
                level_act_payload(&reference, &outcome, &dry_run)?,
                level_act_text(present, past, &reference, &outcome, message, &dry_run),
            ))
        }),
    }
}

/// The payload for a pull-request-level act: the reference, the
/// unified status after the act (`null` in dry-run and when the
/// re-read failed), the re-read failure when the act landed but
/// the status could not be re-read (`null` otherwise), and
/// `dry_run`, plus the plan in dry-run, like the request group's
/// act payloads.
fn level_act_payload(
    reference: &PullRequestRef,
    outcome: &ActOutcome,
    dry_run: &DryRun,
) -> Result<Value, GeectlError> {
    let mut payload = json!({
        "reference": reference.to_string(),
        "status": match outcome.status {
            Some(status) => Value::String(status.as_str().to_string()),
            None => Value::Null,
        },
        "reread_error": match &outcome.reread_error {
            Some(err) => Value::String(err.clone()),
            None => Value::Null,
        },
        "dry_run": dry_run.enabled(),
    });
    add_plan(&mut payload, dry_run);
    Ok(payload)
}

/// The text for a pull-request-level act: the reference first
/// (the coordinate echo), then the status after the act in live
/// mode, the message when one was given — and when the act
/// landed but the status could not be re-read, the note saying
/// so, so the act never reads as failed.
fn level_act_text(
    present: &str,
    past: &str,
    reference: &PullRequestRef,
    outcome: &ActOutcome,
    message: Option<&str>,
    dry_run: &DryRun,
) -> String {
    let mut text = match (dry_run.enabled(), outcome.status, &outcome.reread_error) {
        (true, _, _) => format!("dry-run: would {present} {reference}"),
        (false, Some(status), _) => format!("{past} {reference} (now {})", status.as_str()),
        (false, None, Some(err)) => {
            format!("{past} {reference}, but the status could not be re-read: {err}")
        }
        (false, None, None) => format!("{past} {reference}"),
    };
    if let Some(message) = message {
        if !message.is_empty() {
            text.push_str(&format!(" — {message}"));
        }
    }
    text
}

/// The payload for a comment: the reference, the created comment
/// (`null` in dry-run), and `dry_run`, plus the plan in dry-run.
fn comment_payload(
    reference: &PullRequestRef,
    comment: &Option<ReviewComment>,
    dry_run: &DryRun,
) -> Result<Value, GeectlError> {
    let mut payload = json!({
        "reference": reference.to_string(),
        "comment": match comment {
            Some(comment) => payload_json(comment)?,
            None => Value::Null,
        },
        "dry_run": dry_run.enabled(),
    });
    add_plan(&mut payload, dry_run);
    Ok(payload)
}

/// The text for a comment: the reference first, then the created
/// comment's id and body in live mode.
fn comment_text(
    reference: &PullRequestRef,
    comment: &Option<ReviewComment>,
    body: &str,
    dry_run: &DryRun,
) -> String {
    if dry_run.enabled() {
        format!("dry-run: would comment on {reference}: {body}")
    } else {
        match comment {
            Some(comment) => format!(
                "commented on {reference} (comment {} by {}): {}",
                comment.id, comment.author, comment.body
            ),
            None => format!("commented on {reference}: {body}"),
        }
    }
}

/// The payload for an edit: the reference, the edited pull
/// request (`null` in dry-run), and `dry_run`, plus the plan in
/// dry-run.
fn edit_payload(
    reference: &PullRequestRef,
    pr: &Option<PullRequest>,
    dry_run: &DryRun,
) -> Result<Value, GeectlError> {
    let mut payload = json!({
        "reference": reference.to_string(),
        "pull_request": match pr {
            Some(pr) => payload_json(pr)?,
            None => Value::Null,
        },
        "dry_run": dry_run.enabled(),
    });
    add_plan(&mut payload, dry_run);
    Ok(payload)
}

/// The text for an edit: the reference first, then the
/// requested title and body — the edit's own fields, not the
/// resulting record, so a title-only edit does not echo the
/// unchanged body.
fn edit_text(
    reference: &PullRequestRef,
    title: &Option<String>,
    body: &Option<String>,
    dry_run: &DryRun,
) -> String {
    let mut text = if dry_run.enabled() {
        format!("dry-run: would edit {reference}")
    } else {
        format!("edited {reference}")
    };
    if let Some(title) = title {
        text.push_str(&format!(" — title: {title}"));
    }
    if let Some(body) = body {
        text.push_str(&format!(" — body: {body}"));
    }
    text
}

/// Record a filed submit request or pull request in the checkout
/// at `root`, for `pull-request cleanup` to watch: an OBS id, or a
/// Gitea handle for `update` (the OBS record stands alongside it).
/// A dry run that filed nothing records nothing. A record that
/// fails to write is a warning, not a failed filing: the request
/// was filed, only the bookkeeping failed — but the stale record is
/// cleared best-effort, so a partially written record never
/// authorizes a wipe after the wrong request was accepted.
fn record_submitted_request(root: &std::path::Path, submitted: &Option<Submitted>) {
    let Some(inner) = submitted else {
        return;
    };
    match &inner.reference {
        PullRequestRef::Obs(id) => {
            if let Err(err) = working_copy::record_submitted_request(root, *id) {
                eprintln!("warning: filed obs:{id} but could not record it in the checkout: {err}");
                let _ = working_copy::clear_submitted_request(root);
            }
        }
        PullRequestRef::Gitea { .. } => record_submitted_pull_request(root, submitted),
    }
}

/// Record a filed Gitea pull request in the checkout at `root`,
/// for `pull-request cleanup` to watch. Only the Gitea arm files
/// a pull request: an OBS submit request, or a dry run that filed
/// nothing, records nothing. A record that fails to write is a
/// warning, not a failed filing: the pull request was filed, only
/// the bookkeeping failed — but the stale record is cleared
/// best-effort, so a partially written record never authorizes a
/// wipe after the wrong pull request merged.
fn record_submitted_pull_request(root: &std::path::Path, submitted: &Option<Submitted>) {
    let Some(Submitted {
        reference,
        provenance,
        ..
    }) = submitted
    else {
        return;
    };
    if !matches!(reference, PullRequestRef::Gitea { .. }) {
        return;
    }
    if let Err(err) =
        working_copy::record_submitted_pull_request(root, reference, provenance.as_ref())
    {
        eprintln!("warning: filed {reference} but could not record it in the checkout: {err}");
        let _ = working_copy::clear_submitted_pull_request(root);
    }
}

/// One build root's cleanup outcome: wiped live, planned in
/// dry-run, pending while the request is not accepted, or refused
/// with the reason. The metrics exist only when a wipe — live or
/// planned — measured the root: a pending root carries none, so
/// it never renders synthetic zeros.
struct CleanupRootOutcome {
    root: std::path::PathBuf,
    entries: Option<usize>,
    bytes: Option<u64>,
    status: &'static str,
    refused: Option<String>,
}

/// Clean the local build roots for the submit request or pull
/// request recorded in the working copy in the current directory,
/// when that request is accepted (OBS) or merged (Gitea). The
/// checkout opens first (a local read, no credentials); the state
/// is read once, live only — a dry run plans from the local record
/// alone, with no server read.
fn cleanup(
    debug: &Debug,
    live: bool,
    instance: Option<&str>,
) -> Result<(Value, String), GeectlError> {
    let dry_run = DryRun::new(!live).with_debug(debug.clone());
    let wc = if live {
        working_copy::open(&current_dir()?)
    } else {
        working_copy::open_read(&current_dir()?)
    }?;
    if let Some(id) = working_copy::submitted_request(&wc.root)? {
        return with_obs(debug, live, instance, |obs| {
            let path = config::config_path()?;
            let file_config = config::load_config_at(&path)?;
            let effective = config::effective_config(&file_config)?;
            cleanup_with(obs, &effective.config, &wc, id, &dry_run)
        });
    }
    let Some(reference) = working_copy::submitted_pull_request(&wc.root)? else {
        return cleanup_result(&wc.project, &wc.package, None, None, &[], false, &dry_run);
    };
    match &reference {
        PullRequestRef::Obs(id) => with_obs(debug, live, instance, |obs| {
            let path = config::config_path()?;
            let file_config = config::load_config_at(&path)?;
            let effective = config::effective_config(&file_config)?;
            cleanup_with(obs, &effective.config, &wc, *id, &dry_run)
        }),
        PullRequestRef::Gitea { .. } => with_gitea(debug, live, instance, |gitea| {
            let path = config::config_path()?;
            let file_config = config::load_config_at(&path)?;
            let effective = config::effective_config(&file_config)?;
            // The wipe is local: the OBS client only supplies the
            // local-build vertical, so it needs no credentials.
            let http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
            let base = config::obs_base_url(instance, &file_config)?;
            let obs = ObsClient::with_base(&http, &base)?;
            let client = PullRequestClient::new(None, Some(gitea));
            cleanup_with_gitea(&obs, &client, &effective.config, &wc, &reference, &dry_run)
        }),
    }
}

/// The cleanup body over an already-built client: the state gate
/// and the wipe. Separated from `cleanup` so tests can drive it
/// with a canned request read.
fn cleanup_with(
    obs: &ObsClient,
    effective_config: &config::Config,
    wc: &working_copy::WorkingCopy,
    id: u64,
    dry_run: &DryRun,
) -> Result<(Value, String), GeectlError> {
    let vertical = LocalBuild::from_config(obs, effective_config)?;
    let roots = vertical.roots_for_package(&wc.project, &wc.package)?;
    if dry_run.enabled() {
        // The plan from the local record alone: the state is
        // unknown until the live check, so the roots plan as
        // pending wipes, and nothing is read from the server.
        let mut planned = Vec::new();
        for root in &roots {
            let outcome = vertical.wipe_named_root(root, true)?;
            planned.push(CleanupRootOutcome {
                root: root.clone(),
                entries: Some(outcome.entries),
                bytes: Some(outcome.bytes),
                status: "planned",
                refused: None,
            });
        }
        return cleanup_result(
            &wc.project,
            &wc.package,
            Some(PullRequestRef::Obs(id)),
            None,
            &planned,
            false,
            dry_run,
        );
    }
    let request = obs.show_request(&id.to_string())?;
    // The recorded request must be the one filed from this
    // checkout: a stale or hand-edited record pointing at a
    // foreign accepted request would otherwise wipe this
    // checkout build roots. The request submit action names
    // its source; refuse when no submit action names this
    // checkout project and package.
    let filed_here = request.actions_of(&["submit"]).iter().any(|action| {
        matches!(action, RequestAction::Submit { source_project, source_package, .. }
            if source_project == &wc.project && source_package == &wc.package)
    });
    if !filed_here {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            format!(
                "recorded request obs:{id} was not filed from {}/{}; refusing to wipe its build roots",
                wc.project, wc.package
            ),
        ));
    }
    let state = request.state.name;
    if state != RequestState::Accepted {
        // Pending: the roots are listed with no metrics — the
        // wipe has not run, so there is nothing to measure yet.
        let mut pending = Vec::new();
        for root in &roots {
            pending.push(CleanupRootOutcome {
                root: root.clone(),
                entries: None,
                bytes: None,
                status: "pending",
                refused: None,
            });
        }
        return cleanup_result(
            &wc.project,
            &wc.package,
            Some(PullRequestRef::Obs(id)),
            Some(state.as_str()),
            &pending,
            false,
            dry_run,
        );
    }
    // Accepted: wipe live, collecting refusals instead of stopping
    // at the first one. The record is cleared only when every
    // matching root is gone, so a partial cleanup retries on the
    // next run. The eviction pressure rules do not apply here: the
    // acceptance is the explicit done-signal, and a root rebuilt
    // after the filing still belongs to the same package — only
    // derived build cache goes away, never the working copy. What
    // does apply is the wipe's own safety: the marker must name
    // this project and package, and a locked root is refused,
    // never deleted around.
    let mut outcomes = Vec::new();
    let mut refused = false;
    for root in &roots {
        match vertical.wipe_named_root(root, false) {
            Ok(outcome) => outcomes.push(CleanupRootOutcome {
                root: root.clone(),
                entries: Some(outcome.entries),
                bytes: Some(outcome.bytes),
                status: "wiped",
                refused: None,
            }),
            Err(err) => {
                refused = true;
                outcomes.push(CleanupRootOutcome {
                    root: root.clone(),
                    entries: None,
                    bytes: None,
                    status: "refused",
                    refused: Some(err.to_string()),
                });
            }
        }
    }
    let mut record_cleared = false;
    if !refused {
        // A record that cannot be cleared after its roots are
        // gone fails the cleanup: leaving the record would wipe
        // the same roots again — harmless — but the caller must
        // know the cleanup did not finish, so the failure is an
        // error naming the record, never a stderr note.
        working_copy::clear_submitted_request(&wc.root).map_err(|err| {
            GeectlError::new(
                err.kind(),
                format!(
                    "cleaned the build roots for obs:{id} but could not clear the recorded request: {err}"
                ),
            )
        })?;
        record_cleared = true;
    }
    cleanup_result(
        &wc.project,
        &wc.package,
        Some(PullRequestRef::Obs(id)),
        Some(state.as_str()),
        &outcomes,
        record_cleared,
        dry_run,
    )
}

/// The cleanup body for a recorded Gitea pull request, over an
/// already-built client: the state gate and the wipe. The pull
/// request must be merged: a closed-but-unmerged pull request
/// keeps its roots like a request still in review, and the record
/// stays. Separated from `cleanup` so tests can drive it with a
/// canned pull-request read.
fn cleanup_with_gitea(
    obs: &ObsClient,
    client: &PullRequestClient,
    effective_config: &config::Config,
    wc: &working_copy::WorkingCopy,
    reference: &PullRequestRef,
    dry_run: &DryRun,
) -> Result<(Value, String), GeectlError> {
    let vertical = LocalBuild::from_config(obs, effective_config)?;
    let roots = vertical.roots_for_package(&wc.project, &wc.package)?;
    if dry_run.enabled() {
        // The plan from the local record alone: the state is
        // unknown until the live check, so the roots plan as
        // pending wipes, and nothing is read from the server.
        let mut planned = Vec::new();
        for root in &roots {
            let outcome = vertical.wipe_named_root(root, true)?;
            planned.push(CleanupRootOutcome {
                root: root.clone(),
                entries: Some(outcome.entries),
                bytes: Some(outcome.bytes),
                status: "planned",
                refused: None,
            });
        }
        return cleanup_result(
            &wc.project,
            &wc.package,
            Some(reference.clone()),
            None,
            &planned,
            false,
            dry_run,
        );
    }
    // The recorded pull request must be the one filed from this
    // checkout, pinned at submit time: the record's provenance —
    // the source repo and branch, the base repo and branch, and
    // the instance — must match the live pull request. A handle
    // without provenance is unverifiable and refuses, and the
    // instance must be the client's own: a record filed on
    // another Gitea host never authorizes a wipe here. Both are
    // local checks, so they run before the server read: an
    // unverifiable record fails without the show GETs.
    let provenance = working_copy::submitted_pull_request_provenance(&wc.root)?;
    let Some(provenance) = provenance else {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            format!(
                "recorded pull request {reference} carries no submit-time provenance; refusing to wipe its build roots"
            ),
        ));
    };
    if client.gitea_base_url() != Some(provenance.instance.as_str()) {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            format!(
                "recorded pull request {reference} was filed on another Gitea instance ({}); refusing to wipe its build roots",
                provenance.instance
            ),
        ));
    }
    let pr = client.show(reference)?;
    // A deleted fork leaves the head repo empty on the server, so
    // it refuses too — the record alone no longer authorizes a wipe.
    if pr.source.repository.is_empty() {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            format!(
                "recorded pull request {reference} has no source repo on the server (its fork is gone); refusing to wipe its build roots"
            ),
        ));
    }
    // Gitea owner/repo names are case-insensitive; branches are not.
    if !pr
        .source
        .repository
        .eq_ignore_ascii_case(&provenance.source_repo)
        || pr.source.branch.as_deref() != Some(provenance.source_branch.as_str())
        || !pr
            .target
            .repository
            .eq_ignore_ascii_case(&provenance.base_repo)
        || pr.target.branch.as_deref() != Some(provenance.base_branch.as_str())
    {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            format!(
                "recorded pull request {reference} was not filed from {}/{}; refusing to wipe its build roots",
                wc.project, wc.package
            ),
        ));
    }
    // The scmsync repo is a second guard on top of the
    // provenance pin: the pull request head names the repo it
    // was filed from — the fork — while the target names the
    // parent it goes to, so the target never names this
    // checkout in the fork-to-parent flow: refuse when the head
    // is not the repo this checkout syncs from.
    if let Some(scmsync) = &wc.scmsync_url {
        let parsed = parse_scmsync_url(scmsync)?;
        let scmsync_repo = format!("{}/{}", parsed.owner, parsed.repo);
        if !pr.source.repository.eq_ignore_ascii_case(&scmsync_repo) {
            return Err(GeectlError::new(
                ErrorKind::InvalidInput,
                format!(
                    "recorded pull request {reference} was not filed from {}/{}; refusing to wipe its build roots",
                    wc.project, wc.package
                ),
            ));
        }
    }
    let status = pr.status;
    if status != PullRequestStatus::Merged {
        // Pending: the roots are listed with no metrics — the
        // wipe has not run, so there is nothing to measure yet.
        let mut pending = Vec::new();
        for root in &roots {
            pending.push(CleanupRootOutcome {
                root: root.clone(),
                entries: None,
                bytes: None,
                status: "pending",
                refused: None,
            });
        }
        return cleanup_result(
            &wc.project,
            &wc.package,
            Some(reference.clone()),
            Some(status.as_str()),
            &pending,
            false,
            dry_run,
        );
    }
    // Merged: wipe live, collecting refusals instead of stopping
    // at the first one. The record is cleared only when every
    // matching root is gone, so a partial cleanup retries on the
    // next run.
    let mut outcomes = Vec::new();
    let mut refused = false;
    for root in &roots {
        match vertical.wipe_named_root(root, false) {
            Ok(outcome) => outcomes.push(CleanupRootOutcome {
                root: root.clone(),
                entries: Some(outcome.entries),
                bytes: Some(outcome.bytes),
                status: "wiped",
                refused: None,
            }),
            Err(err) => {
                refused = true;
                outcomes.push(CleanupRootOutcome {
                    root: root.clone(),
                    entries: None,
                    bytes: None,
                    status: "refused",
                    refused: Some(err.to_string()),
                });
            }
        }
    }
    let mut record_cleared = false;
    if !refused {
        // A record that cannot be cleared after its roots are
        // gone fails the cleanup: the caller must know the
        // cleanup did not finish, so the failure is an error
        // naming the record, never a stderr note.
        working_copy::clear_submitted_pull_request(&wc.root).map_err(|err| {
            GeectlError::new(
                err.kind(),
                format!(
                    "cleaned the build roots for {reference} but could not clear the recorded pull request: {err}"
                ),
            )
        })?;
        record_cleared = true;
    }
    cleanup_result(
        &wc.project,
        &wc.package,
        Some(reference.clone()),
        Some(status.as_str()),
        &outcomes,
        record_cleared,
        dry_run,
    )
}

/// The `cleanup` result as JSON: the checkout, the recorded
/// request and its state (`null` in dry-run, where the state is
/// not read), one entry per matching root, and whether the record
/// was cleared.
fn cleanup_result(
    project: &str,
    package: &str,
    recorded: Option<PullRequestRef>,
    state: Option<&str>,
    roots: &[CleanupRootOutcome],
    record_cleared: bool,
    dry_run: &DryRun,
) -> Result<(Value, String), GeectlError> {
    let mut payload = json!({
        "project": project,
        "package": package,
        "recorded": match &recorded {
            Some(reference) => payload_json(reference)?,
            None => Value::Null,
        },
        "state": state,
        "roots": roots
            .iter()
            .map(|outcome| json!({
                "root": outcome.root,
                "entries": outcome.entries,
                "bytes": outcome.bytes,
                "status": outcome.status,
                "refused": outcome.refused,
            }))
            .collect::<Vec<_>>(),
        "record_cleared": record_cleared,
        "dry_run": dry_run.enabled(),
    });
    add_plan(&mut payload, dry_run);
    let mut text = match &recorded {
        Some(reference) => format!("project: {project} package: {package} request: {reference}"),
        None => format!("project: {project} package: {package} request: none recorded"),
    };
    if let Some(state) = state {
        text.push_str(&format!(" state: {state}"));
    }
    for outcome in roots {
        text.push('\n');
        match outcome.status {
            "wiped" => text.push_str(&format!(
                "wiped {} {}",
                outcome.root.display(),
                metrics_text(outcome),
            )),
            "planned" => text.push_str(&format!(
                "would wipe {} {}",
                outcome.root.display(),
                metrics_text(outcome),
            )),
            "pending" => text.push_str(&format!(
                "pending {} {}",
                outcome.root.display(),
                metrics_text(outcome),
            )),
            _ => text.push_str(&format!(
                "refused {}: {}",
                outcome.root.display(),
                outcome.refused.as_deref().unwrap_or("refused")
            )),
        }
    }
    if dry_run.enabled() {
        if let Some(reference) = recorded {
            // The verb matches the arm: OBS requests are
            // accepted, Gitea pull requests are merged.
            let verb = match reference {
                PullRequestRef::Obs(_) => "accepted",
                PullRequestRef::Gitea { .. } => "merged",
            };
            text.push_str(&format!(
                "\nrequest state not read in dry-run; the roots wipe only if {reference} is {verb}"
            ));
        }
    }
    Ok((payload, text))
}

/// One cleanup root's metrics as text: the measured entries and
/// bytes, or "—" when the wipe has not run and there is nothing
/// to measure — a pending or refused root never renders
/// synthetic zeros.
fn metrics_text(outcome: &CleanupRootOutcome) -> String {
    match (outcome.entries, outcome.bytes) {
        (Some(entries), Some(bytes)) => format!("({entries} entries, {bytes} bytes)"),
        _ => "(—)".to_string(),
    }
}

/// The payload for a submit: the filed handle (`null` in
/// dry-run), the superseded handles (`null` in dry-run), and
/// `dry_run`, plus the plan in dry-run.
fn submit_payload(submitted: &Option<Submitted>, dry_run: &DryRun) -> Result<Value, GeectlError> {
    let mut payload = json!({
        "reference": match submitted {
            Some(submitted) => payload_json(&submitted.reference)?,
            None => Value::Null,
        },
        "superseded": match submitted {
            Some(submitted) => {
                let mut items = Vec::new();
                for reference in &submitted.superseded {
                    items.push(payload_json(reference)?);
                }
                Value::Array(items)
            }
            None => Value::Null,
        },
        "dry_run": dry_run.enabled(),
        "freshness": match submitted {
            Some(submitted) => match submitted.freshness {
                Some(freshness) => Value::String(freshness.as_str().to_string()),
                None => Value::Null,
            },
            None => Value::Null,
        },
    });
    add_plan(&mut payload, dry_run);
    Ok(payload)
}

/// The text for a submit: in dry-run, what would be filed and
/// where — the checkout against its target; live, the filed
/// handle and what it superseded.
fn submit_text(target: &SubmitTarget, submitted: &Option<Submitted>, dry_run: &DryRun) -> String {
    if dry_run.enabled() {
        match target {
            SubmitTarget::Obs(payload) => format!(
                "dry-run: would file a submit request for {}/{} to {}",
                payload.source_project(),
                payload.source_package(),
                payload.target_project()
            ),
            SubmitTarget::Gitea {
                owner,
                repo,
                options,
            } => format!(
                "dry-run: would open a pull request for {owner}/{repo} from {} to {}",
                options.head, options.base
            ),
        }
    } else {
        match submitted {
            Some(submitted) => {
                let mut text = format!("filed {}", submitted.reference);
                if !submitted.superseded.is_empty() {
                    let names: Vec<String> = submitted
                        .superseded
                        .iter()
                        .map(ToString::to_string)
                        .collect();
                    text.push_str(&format!(" (supersedes {})", names.join(", ")));
                }
                match submitted.freshness {
                    Some(FreshnessOutcome::SkippedNoToken) => {
                        text.push_str(" (freshness check skipped: no Gitea token configured)")
                    }
                    Some(FreshnessOutcome::SkippedNoClient) => {
                        text.push_str(" (freshness check skipped: no Gitea client configured)")
                    }
                    _ => {}
                }
                text
            }
            // Unreachable: the library returns `Some` live, `None`
            // only in dry-run — but the type allows it, so name it
            // rather than panic.
            None => "filed the submission".to_string(),
        }
    }
}

/// The payload for a comment list: the reference, the comments,
/// and the count.
fn comments_payload(
    reference: &PullRequestRef,
    comments: &[ReviewComment],
) -> Result<Value, GeectlError> {
    let mut items = Vec::new();
    for comment in comments {
        items.push(payload_json(comment)?);
    }
    Ok(json!({
        "reference": reference.to_string(),
        "comments": items,
        "count": comments.len(),
    }))
}

/// The text for a comment list: one header line echoing the
/// reference and the count, then one line per comment — id,
/// author, time when recorded, the diff position when it is a
/// comment on a diff, body, and the parent when it is a reply —
/// or `no comments` under the header when empty.
fn comments_text(reference: &PullRequestRef, comments: &[ReviewComment]) -> String {
    let header = format!(
        "comments for {reference} ({} comment{})",
        comments.len(),
        if comments.len() == 1 { "" } else { "s" }
    );
    if comments.is_empty() {
        return format!("{header}\nno comments");
    }
    let mut lines = vec![header];
    for comment in comments {
        let mut line = format!("comment {} by {}", comment.id, comment.author);
        if !comment.created.is_empty() {
            line.push_str(&format!(" at {}", comment.created));
        }
        if let (Some(target), Some(file), Some(line_number)) =
            (&comment.diff_target, &comment.diff_file, comment.diff_line)
        {
            line.push_str(&format!(
                " on {} {}:{}",
                strip_terminal_controls_marked(target),
                strip_terminal_controls_marked(file),
                line_number
            ));
        }
        line.push_str(&format!(
            ": {}",
            strip_terminal_controls_marked(&comment.body)
        ));
        if let Some(parent) = comment.parent_id {
            line.push_str(&format!(" (reply to {parent})"));
        }
        lines.push(line);
    }
    lines.join("\n")
}

/// The payload for a cancel: the reference, the cancelled names
/// (`null` in dry-run), and `dry_run`, plus the plan in dry-run.
fn cancel_payload(
    reference: &PullRequestRef,
    cancelled: &Option<Vec<String>>,
    dry_run: &DryRun,
) -> Result<Value, GeectlError> {
    let mut payload = json!({
        "reference": reference.to_string(),
        "cancelled": match cancelled {
            Some(cancelled) => Value::Array(
                cancelled.iter().map(|name| Value::String(name.clone())).collect(),
            ),
            None => Value::Null,
        },
        "dry_run": dry_run.enabled(),
    });
    add_plan(&mut payload, dry_run);
    Ok(payload)
}

/// The text for a cancel: the reference first, then the cancelled
/// names in live mode, or the requested names in dry-run.
fn cancel_text(
    reference: &PullRequestRef,
    reviewers: &[String],
    all: bool,
    cancelled: &Option<Vec<String>>,
    dry_run: &DryRun,
) -> String {
    if dry_run.enabled() {
        if matches!(cancelled, Some(cancelled) if cancelled.is_empty()) {
            format!("no pending review requests to cancel on {reference}")
        } else if all {
            format!("dry-run: would cancel all pending review requests on {reference}")
        } else {
            format!(
                "dry-run: would cancel the review request of {} on {reference}",
                reviewers.join(", ")
            )
        }
    } else {
        match cancelled {
            Some(cancelled) if cancelled.is_empty() => {
                format!("no pending review requests to cancel on {reference}")
            }
            Some(cancelled) => format!(
                "cancelled review requests on {reference}: {}",
                cancelled.join(", ")
            ),
            None => format!("cancelled review requests on {reference}"),
        }
    }
}

/// The payload for a build status: the reference, the staging
/// project and package, and the judged verdict — the verdict
/// payload's fields, as `build verdict` carries them.
fn build_status_payload(
    reference: &PullRequestRef,
    status: &PrBuildStatus,
) -> Result<Value, GeectlError> {
    let mut payload = crate::cli_build::verdict_payload(
        &status.coordinates.project,
        &status.coordinates.package,
        &status.outcome,
    );
    if let Value::Object(map) = &mut payload {
        map.insert(
            "reference".to_string(),
            Value::String(reference.to_string()),
        );
    }
    Ok(payload)
}

/// The text for a build status: one header line echoing the
/// reference and the staging coordinates, then the verdict line.
fn build_status_text(reference: &PullRequestRef, status: &PrBuildStatus) -> String {
    format!(
        "build status for {reference} (staging {}/{}):\n{}",
        status.coordinates.project,
        status.coordinates.package,
        crate::cli_build::render_verdict_text(&status.outcome),
    )
}

/// The payload for a staging read: the reference, the staging
/// project and package, and the project's build-results matrix.
fn staging_payload(reference: &PullRequestRef, staging: &PrStaging) -> Result<Value, GeectlError> {
    Ok(json!({
        "reference": reference.to_string(),
        "project": staging.coordinates.project,
        "package": staging.coordinates.package,
        "results": crate::cli_build::results_payload(&staging.results),
    }))
}

/// The text for a staging read: one header line echoing the
/// reference and the staging coordinates, then the results table.
fn staging_text(reference: &PullRequestRef, staging: &PrStaging) -> String {
    format!(
        "staging project for {reference}: {}/{}\n{}",
        staging.coordinates.project,
        staging.coordinates.package,
        crate::cli_build::render_results_text(&staging.results),
    )
}

/// The payload for a review request: the reference, the asked
/// names (`null` in dry-run), the names skipped as already
/// pending (`null` in dry-run: no read runs, so the pending
/// set is unknown, not empty), and `dry_run`, plus the plan
/// in dry-run.
fn request_review_payload(
    reference: &PullRequestRef,
    outcome: &Option<ReviewRequestOutcome>,
    dry_run: &DryRun,
) -> Result<Value, GeectlError> {
    let mut payload = json!({
        "reference": reference.to_string(),
        "requested": match outcome {
            Some(outcome) => Value::Array(
                outcome
                    .requested
                    .iter()
                    .map(|name| Value::String(name.clone()))
                    .collect(),
            ),
            None => Value::Null,
        },
        "skipped": match outcome {
            Some(outcome) => Value::Array(
                outcome
                    .skipped
                    .iter()
                    .map(|name| Value::String(name.clone()))
                    .collect(),
            ),
            None => Value::Null,
        },
        "dry_run": dry_run.enabled(),
    });
    add_plan(&mut payload, dry_run);
    Ok(payload)
}

/// Dedupe the `--reviewer` names, keeping the first occurrence:
/// the dry-run text must agree with the live ask, which asks a
/// repeated name once on OBS. Gitea keeps the raw list: its POST
/// carries every name as given.
fn dedupe_reviewers(reviewers: &[String]) -> Vec<&str> {
    let mut kept = Vec::new();
    for reviewer in reviewers {
        if !kept.contains(&reviewer.as_str()) {
            kept.push(reviewer.as_str());
        }
    }
    kept
}

/// The text for a review request: the reference first, then the
/// asked names in live mode, or the requested names in dry-run.
/// A partial skip names the skipped reviewers: the asked line
/// alone would hide that the ask narrowed.
fn request_review_text(
    reference: &PullRequestRef,
    reviewers: &[String],
    outcome: &Option<ReviewRequestOutcome>,
    dry_run: &DryRun,
) -> String {
    if dry_run.enabled() {
        let names = match reference {
            PullRequestRef::Obs(_) => dedupe_reviewers(reviewers).join(", "),
            PullRequestRef::Gitea { .. } => reviewers.join(", "),
        };
        format!("dry-run: would ask {names} to review {reference}")
    } else {
        match outcome {
            Some(outcome) => {
                let mut text = format!(
                    "asked {} to review {reference}",
                    outcome.requested.join(", ")
                );
                if !outcome.skipped.is_empty() {
                    let names = outcome.skipped.join(", ");
                    let verb = if outcome.skipped.len() == 1 {
                        "has"
                    } else {
                        "have"
                    };
                    text.push_str(&format!("; {names} already {verb} a pending review"));
                }
                text
            }
            None => format!("asked reviewers to review {reference}"),
        }
    }
}

/// Insert the recorded dry-run plan into a payload, in dry-run
/// only: a live run's plan is empty by construction, so the field
/// is omitted there. Mirrors the request group's `add_plan`. The
/// maintenance group reuses it for its own `submit_payload`.
pub(crate) fn add_plan(payload: &mut Value, dry_run: &DryRun) {
    if dry_run.enabled() {
        if let Value::Object(map) = payload {
            map.insert(
                "plan".to_string(),
                Value::Array(dry_run.plan().into_iter().map(Value::String).collect()),
            );
        }
    }
}

/// Show one pull request through the uniform client: the JSON
/// payload is the unified shape, the text its human rendering.
/// Read the diff of a pull request: a content command like
/// `request diff` — the payload carries the reference, the diff
/// and the xml flag, and the text rendering is the diff verbatim.
/// The one exception is an empty diff, which renders an explicit
/// line naming the pull request instead of empty stdout.
fn diff_with(
    client: &PullRequestClient,
    reference: &PullRequestRef,
    xml: bool,
) -> Result<(Value, String), GeectlError> {
    let diff = client.diff(reference, xml)?;
    let payload = json!({
        "reference": reference.to_string(),
        "diff": diff,
        "xml": xml,
    });
    Ok((payload, render_diff_text(reference, &diff)))
}

fn render_diff_text(reference: &PullRequestRef, diff: &str) -> String {
    if diff.is_empty() {
        format!("no diff for pull request {reference}")
    } else {
        diff.to_string()
    }
}

fn show_with(
    client: &PullRequestClient,
    reference: &PullRequestRef,
) -> Result<(Value, String), GeectlError> {
    let pr = client.show(reference)?;
    Ok((payload_json(&pr)?, render_pull_request_text(&pr)))
}

/// Search pull requests through the uniform client: the JSON
/// payload is the list shape with a count plus the skipped
/// read-backs, the text the header plus the table. Skipped
/// read-backs are diagnostics, so they go to stderr, never to
/// the text payload on stdout.
fn search_with(
    client: &PullRequestClient,
    query: &PullRequestSearch,
    coordinates: &str,
) -> Result<(Value, String), GeectlError> {
    let result = client.search(query)?;
    let summaries = result.summaries;
    let skipped = result.skipped;
    let skipped_items = result.skipped_items;
    let mut items = Vec::new();
    for summary in &summaries {
        items.push(payload_json(summary)?);
    }
    let payload = json!({
        "pull_requests": items,
        "count": summaries.len(),
        "skipped": skipped
            .iter()
            .map(|backend| json!({
                "backend": backend.as_str(),
                "reason": skipped_arm_reason(*backend),
            }))
            .collect::<Vec<_>>(),
        "skipped_items": skipped_items,
    });
    for line in skipped_lines(&skipped_items) {
        eprintln!("{line}");
    }
    Ok((
        payload,
        render_search_text(coordinates, &summaries, &skipped)?,
    ))
}

/// One stderr line per skipped read-back: the reference and the
/// error that skipped it.
fn skipped_lines(skipped: &[SkippedSearchItem]) -> Vec<String> {
    skipped
        .iter()
        .map(|item| format!("skipped: {}: {}", item.reference, item.error))
        .collect()
}

/// Serialize a pull-request shape to its JSON payload value.
pub(crate) fn payload_json<T: Serialize>(value: &T) -> Result<Value, GeectlError> {
    serde_json::to_value(value).map_err(|err| {
        GeectlError::new(
            ErrorKind::InternalError,
            format!("cannot serialize the pull-request payload: {err}"),
        )
    })
}

// ---------- Text renderers ----------

/// The `show` text: the reference first (the coordinate echo),
/// then the fields in order — title and description only when
/// present, the merge flags and the merge-base only when set,
/// when non-empty, one line per review, the labels last.
fn render_pull_request_text(pr: &PullRequest) -> String {
    let mut lines = vec![format!("reference: {}", pr.reference)];
    if !pr.title.is_empty() {
        lines.push(format!(
            "title: {}",
            strip_terminal_controls_marked(&pr.title)
        ));
    }
    lines.push(format!("author: {}", pr.author));
    lines.push(format!("state: {}", pr.status.as_str()));
    if !pr.description.is_empty() {
        lines.push(format!(
            "description: {}",
            strip_terminal_controls_marked(&pr.description)
        ));
    }
    if pr.draft {
        lines.push("draft: true".to_string());
    }
    if pr.merged {
        lines.push("merged: true".to_string());
    }
    if let Some(mergeable) = pr.mergeable {
        lines.push(format!("mergeable: {mergeable}"));
    }
    if let Some(merge_base) = &pr.merge_base {
        lines.push(format!(
            "merge-base: {}",
            strip_terminal_controls(merge_base)
        ));
    }
    if let Some(text) = endpoint_text(&pr.source) {
        lines.push(format!("source: {text}"));
    }
    if let Some(text) = endpoint_text(&pr.target) {
        lines.push(format!("target: {text}"));
    }
    if pr.action_count > 1 {
        lines.push(format!("actions: {}", pr.action_count));
    }
    for (index, review) in pr.reviews.iter().enumerate() {
        lines.push(format!(
            "review {}: {} {}",
            index + 1,
            review.reviewer,
            review.state.as_str()
        ));
        if !review.comment.is_empty() {
            lines.push(format!(
                "review {} comment: {}",
                index + 1,
                strip_terminal_controls_marked(&review.comment)
            ));
        }
        if let Some(when) = &review.when {
            lines.push(format!("review {} at: {}", index + 1, when));
        }
    }
    if !pr.labels.is_empty() {
        lines.push(format!(
            "labels: {}",
            pr.labels
                .iter()
                .map(|label| strip_terminal_controls_marked(label))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    lines.join("\n")
}

/// One endpoint as text: the repository, the branch in
/// parentheses when present, the commit SHA when present. `None`
/// when the endpoint is entirely empty — a delete request has no
/// source, and the line is omitted rather than rendered blank.
fn endpoint_text(endpoint: &PullRequestEndpoint) -> Option<String> {
    if endpoint.repository.is_empty() && endpoint.branch.is_none() && endpoint.commit.is_none() {
        return None;
    }
    let mut parts = Vec::new();
    if !endpoint.repository.is_empty() {
        parts.push(endpoint.repository.clone());
    }
    if let Some(branch) = &endpoint.branch {
        parts.push(format!("({branch})"));
    }
    if let Some(commit) = &endpoint.commit {
        parts.push(commit.clone());
    }
    Some(parts.join(" "))
}

/// The coordinate filters as one echo string: ` backend=obs
/// state=open creator=scarabeusiv`, or empty when no filter was
/// given. Only the given filters are echoed.
fn search_coordinates(filters: &[(&str, &[String])]) -> String {
    let coordinates: Vec<String> = filters
        .iter()
        .filter(|(_, values)| !values.is_empty())
        .map(|(key, values)| format!("{key}={}", values.join(",")))
        .collect();
    if coordinates.is_empty() {
        String::new()
    } else {
        format!(" {}", coordinates.join(" "))
    }
}

/// One header line echoing the search coordinates and the result
/// count: `search backend=obs state=open (2 pull requests)`, or
/// `search (0 pull requests)` when no filter was given.
fn search_header(coordinates: &str, count: usize) -> String {
    format!(
        "search{coordinates} ({} pull request{})",
        count,
        if count == 1 { "" } else { "s" }
    )
}

/// The search text: one header line echoing the coordinates, then
/// the table (reference, state, author, source, target — plus an
/// ACTIONS column only when some row carries more than one action)
/// — or `no pull requests` under the header when nothing matched —
/// then a note per arm the search skipped for missing credentials.
fn render_search_text(
    coordinates: &str,
    summaries: &[PullRequestSummary],
    skipped: &[PullRequestBackend],
) -> Result<String, GeectlError> {
    let header = search_header(coordinates, summaries.len());
    let mut text = if summaries.is_empty() {
        format!("{header}\nno pull requests")
    } else {
        // The ACTIONS column exists only when some row carries
        // more than one action: a column of empty cells says
        // nothing and changes the table shape for pre-existing
        // consumers of single-action output.
        let multi_action = summaries.iter().any(|summary| summary.action_count > 1);
        let rows: Vec<Vec<String>> = summaries
            .iter()
            .map(|summary| {
                let mut row = vec![
                    summary.reference.to_string(),
                    summary.status.as_str().to_string(),
                    summary.author.clone(),
                    endpoint_cell(&summary.source),
                    endpoint_cell(&summary.target),
                ];
                if multi_action {
                    row.push(summary.action_count.to_string());
                }
                row
            })
            .collect();
        let mut headers = vec!["REFERENCE", "STATE", "AUTHOR", "SOURCE", "TARGET"];
        if multi_action {
            headers.push("ACTIONS");
        }
        format!("{header}\n{}", render_table(&headers, &rows)?)
    };
    for backend in skipped {
        text.push_str(&format!(
            "\nnote: skipped the {} arm: {}",
            backend.as_str(),
            skipped_arm_reason(*backend)
        ));
    }
    Ok(text)
}

/// One endpoint as a table cell: the repository, the branch in
/// parentheses when present. The commit SHA stays JSON-only (and
/// in the `show` text): a 40-hex SHA in a table cell would widen
/// every row.
fn endpoint_cell(endpoint: &PullRequestEndpoint) -> String {
    if endpoint.repository.is_empty() {
        return match &endpoint.branch {
            // A deleted fork: the repo is gone, but the branch the
            // PR came from is still known — name it, so the cell
            // is not blank while the JSON carries the branch.
            Some(branch) => format!("({branch})"),
            None => String::new(),
        };
    }
    match &endpoint.branch {
        Some(branch) => format!("{} ({branch})", endpoint.repository),
        None => endpoint.repository.clone(),
    }
}

/// A table with a header and space-aligned columns, never truncated:
/// the last column is unpadded, the rest are padded to the widest
/// cell, and columns are joined with two spaces. A row with the
/// wrong cell count is an internal error: the table is built from
/// library shapes, so a mismatch is a caller bug, and the CLI
/// reports it instead of panicking.
fn render_table(headers: &[&str], rows: &[Vec<String>]) -> Result<String, GeectlError> {
    let mut widths: Vec<usize> = headers
        .iter()
        .map(|header| header.chars().count())
        .collect();
    for row in rows {
        if row.len() != headers.len() {
            return Err(GeectlError::new(
                ErrorKind::InternalError,
                format!(
                    "search table row has {} cells, headers have {}",
                    row.len(),
                    headers.len()
                ),
            ));
        }
        for (index, cell) in row.iter().enumerate() {
            widths[index] = widths[index].max(cell.chars().count());
        }
    }
    let render_row = |cells: &[String]| -> String {
        cells
            .iter()
            .enumerate()
            .map(|(index, cell)| {
                if index + 1 == cells.len() {
                    cell.clone()
                } else {
                    format!("{:<width$}", cell, width = widths[index])
                }
            })
            .collect::<Vec<_>>()
            .join("  ")
    };
    let mut lines = vec![render_row(
        &headers.iter().map(ToString::to_string).collect::<Vec<_>>(),
    )];
    for row in rows {
        lines.push(render_row(row));
    }
    Ok(lines.join("\n"))
}

// ---------- Tests ----------
// Fixture pull requests come from the library's `from_obs` on
// server-shaped XML and `from_gitea` on server-shaped JSON, so the
// converters and renderers are tested against the same documents
// the client reads.

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gitea::{GiteaPullRequest, GiteaReview, PrCreateOptions};
    use crate::http::HttpClient;
    use crate::local_build::RootMarker;
    use crate::obs::test_support::{basic_credentials, FakeHttp};
    use crate::obs::{
        parse_request, BuildResult, BuildResults, BuildVerdict, FreshnessOutcome,
        PackageBuildStatus, SrPayload, VerdictOutcome,
    };
    use crate::pull_request::{
        git_submit_parts, resolve_git_submit_target, ReviewRequestOutcome, StagingCoordinates,
        SubmittedProvenance,
    };

    const REQUEST_XML: &str = r#"<request creator="creator" id="123">
  <action type="submit">
    <source package="abc" project="xyz" />
    <options>
      <sourceupdate>cleanup</sourceupdate>
      <updatelink>1</updatelink>
    </options>
    <acceptinfo rev="5" srcmd5="deadbeefdeadbeefdeadbeefdeadbeef" />
  </action>
  <action type="add_role">
    <target project="home:foo" />
    <person name="bar" role="maintainer" />
    <group name="groupxyz" role="reader" />
  </action>
  <state approver="someone" name="review" when="2010-12-27T01:36:29" who="abc" />
  <review by_group="group1" state="new" when="2010-12-28T00:11:22" who="abc">
    <comment>review start</comment>
  </review>
  <history when="2010-12-11T00:00:00" who="creator">
    <description>Created request</description>
  </history>
</request>"#;

    /// A pull-request JSON body, shaped like Gitea 1.24.7 answers.
    const PR_JSON: &str = r#"{"number": 122, "user": {"login": "scarabeusiv"}, "title": "change_review_state", "body": "A test PR body.", "labels": [{"name": "bug"}], "state": "open", "draft": false, "merged": false, "mergeable": true, "head": {"label": "scarabeusiv:change-review-state", "ref": "change-review-state", "sha": "e490820bfabf010f5f267335067a52757aca72af2f62b02e38dad0d43a50f7aa", "repo": {"full_name": "scarabeusiv/geectl"}}, "base": {"label": "main", "ref": "main", "sha": "e490820bfabf010f5f267335067a52757aca72af2f62b02e38dad0d43a50f7aa", "repo": {"full_name": "openSUSE/geectl"}}}"#;

    /// Two reviews, shaped like Gitea 1.24.7 answers.
    const REVIEWS_JSON: &str = r#"[{"user": {"login": "plusky"}, "state": "APPROVED", "body": "Looks good.", "dismissed": false, "submitted_at": "2026-11-22T19:52:58Z"}, {"user": {"login": "mimi1vx"}, "state": "COMMENT", "body": "One nit.", "dismissed": false, "submitted_at": "2026-11-22T19:53:10Z"}]"#;

    fn fixture_obs_pull_request() -> PullRequest {
        let request = parse_request(REQUEST_XML).expect("fixture request parses");
        PullRequest::from_obs(&request).expect("fixture request maps")
    }

    fn fixture_gitea_pull_request() -> PullRequest {
        let pr: GiteaPullRequest = serde_json::from_str(PR_JSON).expect("fixture PR parses");
        let reviews: Vec<GiteaReview> =
            serde_json::from_str(REVIEWS_JSON).expect("fixture reviews parse");
        PullRequest::from_gitea("openSUSE", "geectl", &pr, &reviews).expect("fixture PR maps")
    }

    #[test]
    fn request_review_text_dry_run_dedupes_repeated_obs_reviewers() {
        let reference = PullRequestRef::Obs(1398977);
        let reviewers = vec!["bob".to_string(), "bob".to_string()];
        let text = request_review_text(&reference, &reviewers, &None, &DryRun::new(true));
        assert_eq!(text, "dry-run: would ask bob to review obs:1398977");
    }

    #[test]
    fn request_review_text_dry_run_keeps_gitea_reviewers_verbatim() {
        let reference = PullRequestRef::Gitea {
            owner: "openSUSE".to_string(),
            repo: "geectl".to_string(),
            number: 122,
        };
        let reviewers = vec!["bob".to_string(), "bob".to_string()];
        let text = request_review_text(&reference, &reviewers, &None, &DryRun::new(true));
        assert_eq!(
            text,
            "dry-run: would ask bob, bob to review gitea:openSUSE/geectl#122"
        );
    }

    #[test]
    fn request_review_text_live_names_the_skipped_reviewers() {
        let reference = PullRequestRef::Obs(1398977);
        let outcome = Some(ReviewRequestOutcome {
            requested: vec!["carol".to_string()],
            skipped: vec!["bob".to_string()],
        });
        let text = request_review_text(&reference, &[], &outcome, &DryRun::new(false));
        assert_eq!(
            text,
            "asked carol to review obs:1398977; bob already has a pending review"
        );
    }

    #[test]
    fn request_review_payload_carries_the_skipped_names() {
        let reference = PullRequestRef::Obs(1398977);
        let outcome = Some(ReviewRequestOutcome {
            requested: vec!["carol".to_string()],
            skipped: vec!["bob".to_string()],
        });
        let payload = request_review_payload(&reference, &outcome, &DryRun::new(false)).unwrap();
        assert_eq!(payload["requested"], json!(["carol"]));
        assert_eq!(payload["skipped"], json!(["bob"]));
        assert_eq!(payload["dry_run"], false);
    }

    #[test]
    fn request_review_payload_dry_run_reports_unknown_skips_as_null() {
        let reference = PullRequestRef::Obs(1398977);
        let payload = request_review_payload(&reference, &None, &DryRun::new(true)).unwrap();
        assert!(payload["requested"].is_null());
        assert!(payload["skipped"].is_null());
        assert_eq!(payload["dry_run"], true);
    }

    #[test]
    fn dedupe_reviewers_keeps_the_first_occurrence() {
        assert_eq!(
            dedupe_reviewers(&["bob".to_string(), "alice".to_string(), "bob".to_string()]),
            vec!["bob", "alice"]
        );
    }

    #[test]
    fn pull_request_json_and_text_agree() {
        let pr = fixture_gitea_pull_request();
        let payload = payload_json(&pr).unwrap();
        assert_eq!(payload["reference"], "gitea:openSUSE/geectl#122");
        assert_eq!(payload["title"], "change_review_state");
        assert_eq!(payload["description"], "A test PR body.");
        assert_eq!(payload["author"], "scarabeusiv");
        assert_eq!(payload["status"], "open");
        assert_eq!(payload["draft"], false);
        assert_eq!(payload["merged"], false);
        assert_eq!(payload["mergeable"], true);
        assert_eq!(payload["merge_base"], serde_json::Value::Null);
        assert_eq!(payload["source"]["repository"], "scarabeusiv/geectl");
        assert_eq!(payload["source"]["branch"], "change-review-state");
        assert_eq!(payload["target"]["repository"], "openSUSE/geectl");
        assert_eq!(payload["target"]["branch"], "main");
        assert_eq!(payload["reviews"][0]["reviewer"], "plusky");
        assert_eq!(payload["reviews"][0]["state"], "approved");
        assert_eq!(payload["reviews"][0]["comment"], "Looks good.");
        assert_eq!(payload["labels"][0], "bug");

        // Every id, name and revision in the JSON appears in the text.
        let text = render_pull_request_text(&pr);
        for expected in [
            "gitea:openSUSE/geectl#122",
            "change_review_state",
            "A test PR body.",
            "scarabeusiv",
            "open",
            "scarabeusiv/geectl",
            "change-review-state",
            "e490820bfabf010f5f267335067a52757aca72af2f62b02e38dad0d43a50f7aa",
            "openSUSE/geectl",
            "main",
            "plusky",
            "approved",
            "Looks good.",
            "mimi1vx",
            "commented",
            "One nit.",
            "bug",
        ] {
            assert!(
                text.contains(expected),
                "text missing {expected:?}:\n{text}"
            );
        }
    }

    #[test]
    fn gitea_mapping_strips_terminal_controls_from_free_text_fields() {
        // The Gitea arm maps server text into the unified PR: title,
        // body, review comments, and label names are stripped at the
        // mapping, so no downstream surface can print them.
        let mut pr: GiteaPullRequest = serde_json::from_str(PR_JSON).expect("fixture PR parses");
        pr.title = "ti\u{1b}[2Jtle".to_string();
        pr.body = Some("bo\u{7}dy\nline".to_string());
        pr.labels[0].name = "la\u{202e}bel".to_string();
        let mut reviews: Vec<GiteaReview> =
            serde_json::from_str(REVIEWS_JSON).expect("fixture reviews parse");
        reviews[0].body = Some("re\u{1b}]8;;http://x\u{7}view".to_string());
        let pr =
            PullRequest::from_gitea("openSUSE", "geectl", &pr, &reviews).expect("fixture PR maps");
        assert_eq!(pr.title, "ti[2Jtle");
        assert_eq!(pr.description, "body\nline");
        assert_eq!(pr.labels, vec!["label".to_string()]);
        assert_eq!(pr.reviews[0].comment, "re]8;;http://xview");
    }

    #[test]
    fn pull_request_text_marks_stripped_terminal_controls_in_free_text_fields() {
        // Free text from the server reaches the terminal through the
        // PR render: escape sequences, carriage returns, bells, and
        // bidirectional marks are stripped, leaving a marker where
        // characters were removed, while newlines survive.
        let mut pr = fixture_gitea_pull_request();
        pr.title = "ti\u{1b}[2Jtle".to_string();
        pr.description = "de\u{7}sc\nription".to_string();
        pr.reviews[0].comment = "re\u{202e}view".to_string();
        pr.labels = vec!["la\rbel".to_string()];
        let text = render_pull_request_text(&pr);
        assert!(!text.contains('\u{1b}'), "text: {text}");
        assert!(!text.contains('\u{7}'), "text: {text}");
        assert!(!text.contains('\r'), "text: {text}");
        assert!(!text.contains('\u{202e}'), "text: {text}");
        assert!(text.contains("title: ti…[2Jtle"), "text: {text}");
        assert!(text.contains("description: de…sc\nription"), "text: {text}");
        assert!(text.contains("review 1 comment: re…view"), "text: {text}");
        assert!(text.contains("labels: la…bel"), "text: {text}");
    }

    #[test]
    fn obs_show_text_skips_the_absent_title_and_empty_target() {
        let pr = fixture_obs_pull_request();
        assert_eq!(pr.title, "");
        assert_eq!(pr.target.repository, "");
        let text = render_pull_request_text(&pr);
        assert!(
            !text.contains("title:"),
            "empty title must not render:\n{text}"
        );
        assert!(
            !text.contains("target:"),
            "empty target must not render:\n{text}"
        );
        for expected in [
            "obs:123",
            "creator",
            "open",
            "xyz/abc",
            "group group1",
            "review start",
        ] {
            assert!(
                text.contains(expected),
                "text missing {expected:?}:\n{text}"
            );
        }
    }

    #[test]
    fn show_text_names_the_merge_base() {
        let mut pr = fixture_gitea_pull_request();
        pr.merge_base = Some("0123456789abcdef0123456789abcdef01234567".to_string());
        let text = render_pull_request_text(&pr);
        assert!(
            text.contains("merge-base: 0123456789abcdef0123456789abcdef01234567"),
            "the text must name the merge base:\n{text}"
        );
    }

    #[test]
    fn show_text_strips_terminal_controls_from_the_merge_base() {
        // The merge base is server text like the title: control
        // characters must not reach the terminal through show text.
        let mut pr = fixture_gitea_pull_request();
        pr.merge_base = Some("0123456789abcdef\u{1b}[31m01234567".to_string());
        let text = render_pull_request_text(&pr);
        assert!(
            text.contains("merge-base: 0123456789abcdef[31m01234567"),
            "the text must name the stripped merge base:\n{text}"
        );
        assert!(
            !text.contains('\u{1b}'),
            "no escape must survive the render:\n{text}"
        );
    }

    #[test]
    fn search_text_renders_a_table_and_names_the_empty_case() {
        let gitea_pr: GiteaPullRequest = serde_json::from_str(PR_JSON).expect("fixture PR parses");
        let summary = PullRequestSummary::from_gitea("openSUSE", "geectl", &gitea_pr)
            .expect("fixture PR maps");
        let text = render_search_text("", &[summary], &[]).expect("table renders");
        let mut lines = text.lines();
        let header = lines.next().expect("a header line");
        assert_eq!(header, "search (1 pull request)");
        let columns = lines.next().expect("a column header line");
        assert!(columns.contains("REFERENCE"));
        assert!(columns.contains("STATE"));
        assert!(columns.contains("AUTHOR"));
        assert!(columns.contains("SOURCE"));
        assert!(columns.contains("TARGET"));
        assert!(
            !columns.contains("ACTIONS"),
            "a single-action table carries no ACTIONS column:\n{text}"
        );
        let row = lines.next().expect("a row line");
        assert!(row.contains("gitea:openSUSE/geectl#122"));
        assert!(row.contains("open"));
        assert!(row.contains("scarabeusiv"));
        assert!(row.contains("scarabeusiv/geectl (change-review-state)"));
        assert!(row.contains("openSUSE/geectl (main)"));
        assert_eq!(
            render_search_text(" backend=gitea", &[], &[]).expect("empty table renders"),
            "search backend=gitea (0 pull requests)\nno pull requests"
        );
    }

    #[test]
    fn search_text_shows_the_actions_column_only_for_multi_action_rows() {
        let request = parse_request(REQUEST_XML).expect("fixture request parses");
        let summary = PullRequestSummary::from_obs(&request).expect("fixture request maps");
        assert_eq!(summary.action_count, 2);
        let text = render_search_text("", &[summary], &[]).expect("table renders");
        let mut lines = text.lines();
        let columns = lines.nth(1).expect("a column header line");
        assert!(columns.contains("ACTIONS"), "columns: {columns}");
        let row = lines.next().expect("a row line");
        assert!(row.trim_end().ends_with('2'), "row: {row}");
    }

    #[test]
    fn search_text_omits_skipped_items() {
        let gitea_pr: GiteaPullRequest = serde_json::from_str(PR_JSON).expect("fixture PR parses");
        let summary = PullRequestSummary::from_gitea("openSUSE", "geectl", &gitea_pr)
            .expect("fixture PR maps");
        let text = render_search_text("", &[summary], &[]).expect("table renders");
        assert!(
            !text.contains("skipped:"),
            "skipped read-backs are stderr diagnostics, never stdout text:\n{text}"
        );
        let text = render_search_text("", &[], &[]).expect("empty table renders");
        assert!(
            !text.contains("skipped:"),
            "an empty search still carries no skip lines:\n{text}"
        );
    }

    #[test]
    fn skipped_lines_name_each_skip() {
        let skipped = vec![SkippedSearchItem {
            reference: PullRequestRef::Gitea {
                owner: "openSUSE".to_string(),
                repo: "geectl".to_string(),
                number: 123,
            },
            kind: ErrorKind::NotFound,
            error: "not_found: the requested resource does not exist".to_string(),
        }];
        assert_eq!(
            skipped_lines(&skipped),
            vec!["skipped: gitea:openSUSE/geectl#123: not_found: the requested resource does not exist"]
        );
        assert!(skipped_lines(&[]).is_empty());
    }

    #[test]
    fn search_payload_carries_skipped_items() {
        let issues = format!(
            "[{}, {}]",
            r#"{"number": 122, "user": {"login": "scarabeusiv"}, "title": "change_review_state", "body": "A test PR body.", "labels": [], "state": "open", "pull_request": {"merged": false, "draft": false}, "repository": {"full_name": "openSUSE/geectl"}}"#,
            r#"{"number": 123, "user": {"login": "scarabeusiv"}, "title": "change_review_state", "body": "A test PR body.", "labels": [], "state": "open", "pull_request": {"merged": false, "draft": false}, "repository": {"full_name": "openSUSE/geectl"}}"#,
        );
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/issues/search?type=pulls&state=open&page=1&limit=50",
                &issues,
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                PR_JSON,
            )
            .with_get_error(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/123",
                ErrorKind::NotFound,
            );
        let gitea = GiteaClient::with_base(
            &http,
            "https://src.opensuse.org",
            Credentials::Bearer {
                token: "test-token".to_string(),
            },
        )
        .unwrap();
        let client = PullRequestClient::new(None, Some(&gitea));
        let query = PullRequestSearch {
            backend: Some(PullRequestBackend::Gitea),
            ..Default::default()
        };
        let (payload, text) = search_with(&client, &query, " backend=gitea").unwrap();
        assert_eq!(payload["count"], 1);
        assert_eq!(payload["pull_requests"].as_array().unwrap().len(), 1);
        assert_eq!(payload["skipped_items"].as_array().unwrap().len(), 1);
        assert_eq!(
            payload["skipped_items"][0]["reference"],
            "gitea:openSUSE/geectl#123"
        );
        assert_eq!(payload["skipped_items"][0]["kind"], "not_found");
        assert!(
            !payload["skipped_items"][0]["error"]
                .as_str()
                .unwrap()
                .is_empty(),
            "the skipped item must carry the error: {}",
            payload["skipped_items"][0]
        );
        assert!(
            !text.contains("skipped:"),
            "skipped read-backs are stderr diagnostics, never stdout text:\n{text}"
        );
    }

    #[test]
    fn deleted_fork_source_renders_its_branch_in_both_formats() {
        let mut pr = fixture_gitea_pull_request();
        pr.source.repository = String::new();
        let text = render_pull_request_text(&pr);
        assert!(
            text.contains("source: (change-review-state)"),
            "a deleted-fork source must name its branch without a blank repository:\n{text}"
        );
        let gitea_pr: GiteaPullRequest = serde_json::from_str(PR_JSON).expect("fixture PR parses");
        let mut summary = PullRequestSummary::from_gitea("openSUSE", "geectl", &gitea_pr)
            .expect("fixture PR maps");
        summary.source.repository = String::new();
        let table = render_search_text("", &[summary], &[]).expect("table renders");
        assert!(
            table.contains("(change-review-state)"),
            "the search table must name the deleted-fork branch:\n{table}"
        );
    }

    #[test]
    fn show_text_names_a_multi_action_request() {
        let pr = fixture_obs_pull_request();
        assert_eq!(pr.action_count, 2);
        let text = render_pull_request_text(&pr);
        assert!(
            text.contains("actions: 2"),
            "the text must name the action count:\n{text}"
        );
        let single = fixture_gitea_pull_request();
        assert_eq!(single.action_count, 1);
        assert!(
            !render_pull_request_text(&single).contains("actions:"),
            "a single-action PR names no count"
        );
    }

    #[test]
    fn search_table_names_a_multi_action_request() {
        let request = parse_request(REQUEST_XML).expect("fixture request parses");
        let summary = PullRequestSummary::from_obs(&request).expect("fixture request maps");
        assert_eq!(summary.action_count, 2);
        let table = render_search_text("", &[summary], &[]).expect("table renders");
        let row = table.lines().nth(2).expect("a row line");
        assert_eq!(row.split_whitespace().last(), Some("2"));
    }

    #[test]
    fn search_coordinates_echo_only_the_given_filters() {
        assert_eq!(search_coordinates(&[]), "");
        assert_eq!(
            search_coordinates(&[
                ("backend", &["gitea".to_string()]),
                ("state", &["open".to_string(), "merged".to_string()]),
                ("creator", &[]),
                ("reviewer", &["scarabeus_iv".to_string()]),
            ]),
            " backend=gitea state=open,merged reviewer=scarabeus_iv"
        );
        assert_eq!(search_header("", 0), "search (0 pull requests)");
        assert_eq!(
            search_header(" backend=gitea state=open", 2),
            "search backend=gitea state=open (2 pull requests)"
        );
    }

    fn fixture_opinion() -> ReviewOpinion {
        ReviewOpinion {
            reviewer: "plusky".to_string(),
            team_id: None,
            group: None,
            state: crate::pull_request::OpinionState::Approved,
            comment: "Looks good.".to_string(),
            when: Some("2026-11-22T19:52:58Z".to_string()),
        }
    }

    fn fixture_comment() -> ReviewComment {
        ReviewComment {
            id: 7,
            author: "plusky".to_string(),
            created: "2026-11-22T19:52:58Z".to_string(),
            body: "One nit.".to_string(),
            parent_id: None,
            diff_target: None,
            diff_file: None,
            diff_line: None,
        }
    }

    fn gitea_reference() -> PullRequestRef {
        PullRequestRef::Gitea {
            owner: "openSUSE".to_string(),
            repo: "geectl".to_string(),
            number: 122,
        }
    }

    #[test]
    fn approve_json_and_text_agree() {
        let reference = gitea_reference();
        let opinion = Some(fixture_opinion());
        let dry_run = DryRun::new(false);
        let payload = review_act_payload(&reference, &opinion, None, &dry_run).unwrap();
        assert_eq!(payload["reference"], "gitea:openSUSE/geectl#122");
        assert_eq!(payload["review"]["reviewer"], "plusky");
        assert_eq!(payload["review"]["state"], "approved");
        assert_eq!(payload["review"]["comment"], "Looks good.");
        assert_eq!(payload["review"]["when"], "2026-11-22T19:52:58Z");
        assert_eq!(payload["dry_run"], false);
        assert_eq!(payload["commit"], serde_json::Value::Null);
        assert!(payload.get("plan").is_none());

        let text = review_act_text(
            "approve",
            "approved",
            &reference,
            &opinion,
            Some("Looks good."),
            None,
            &dry_run,
        );
        for expected in [
            "gitea:openSUSE/geectl#122",
            "approved",
            "plusky",
            "Looks good.",
        ] {
            assert!(
                text.contains(expected),
                "text missing {expected:?}:\n{text}"
            );
        }
    }

    #[test]
    fn review_act_dry_run_reports_no_opinion_and_carries_the_plan() {
        let reference = gitea_reference();
        let dry_run = DryRun::new(true);
        dry_run.allow("approve pull request openSUSE/geectl#122");
        let payload = review_act_payload(&reference, &None, None, &dry_run).unwrap();
        assert_eq!(payload["review"], serde_json::Value::Null);
        assert_eq!(payload["dry_run"], true);
        assert_eq!(
            payload["plan"][0],
            "[dry-run] would: approve pull request openSUSE/geectl#122"
        );

        let text = review_act_text(
            "approve",
            "approved",
            &reference,
            &None,
            Some("Looks good."),
            None,
            &dry_run,
        );
        assert_eq!(
            text,
            "dry-run: would approve gitea:openSUSE/geectl#122 — Looks good."
        );
    }

    #[test]
    fn comment_json_and_text_agree() {
        let reference = gitea_reference();
        let comment = Some(fixture_comment());
        let dry_run = DryRun::new(false);
        let payload = comment_payload(&reference, &comment, &dry_run).unwrap();
        assert_eq!(payload["reference"], "gitea:openSUSE/geectl#122");
        assert_eq!(payload["comment"]["id"], 7);
        assert_eq!(payload["comment"]["author"], "plusky");
        assert_eq!(payload["comment"]["body"], "One nit.");
        assert_eq!(payload["dry_run"], false);

        let text = comment_text(&reference, &comment, "One nit.", &dry_run);
        for expected in [
            "gitea:openSUSE/geectl#122",
            "comment 7",
            "plusky",
            "One nit.",
        ] {
            assert!(
                text.contains(expected),
                "text missing {expected:?}:\n{text}"
            );
        }

        let dry_run = DryRun::new(true);
        let text = comment_text(&reference, &None, "One nit.", &dry_run);
        assert_eq!(
            text,
            "dry-run: would comment on gitea:openSUSE/geectl#122: One nit."
        );
    }

    #[test]
    fn comments_json_and_text_agree() {
        let reference = gitea_reference();
        let mut reply = fixture_comment();
        reply.id = 8;
        reply.parent_id = Some(7);
        reply.body = "Fixed.".to_string();
        let comments = vec![fixture_comment(), reply];
        let payload = comments_payload(&reference, &comments).unwrap();
        assert_eq!(payload["reference"], "gitea:openSUSE/geectl#122");
        assert_eq!(payload["count"], 2);
        assert_eq!(payload["comments"][1]["parent_id"], 8 - 1);

        let text = comments_text(&reference, &comments);
        for expected in [
            "comments for gitea:openSUSE/geectl#122 (2 comments)",
            "comment 7 by plusky at 2026-11-22T19:52:58Z: One nit.",
            "comment 8 by plusky at 2026-11-22T19:52:58Z: Fixed. (reply to 7)",
        ] {
            assert!(
                text.contains(expected),
                "text missing {expected:?}:\n{text}"
            );
        }
        assert_eq!(
            comments_text(&reference, &[]),
            "comments for gitea:openSUSE/geectl#122 (0 comments)\nno comments"
        );
    }

    #[test]
    fn comments_text_marks_stripped_terminal_controls_in_bodies() {
        // Comment bodies are free text from another user: escape
        // sequences, bells, and bidirectional marks are stripped at
        // the render, leaving a marker where characters were
        // removed.
        let reference = gitea_reference();
        let mut comment = fixture_comment();
        comment.body = "fi\u{1b}[2Jx\u{7}ed\nline\u{202e}two".to_string();
        let text = comments_text(&reference, &[comment]);
        assert!(!text.contains('\u{1b}'), "text: {text}");
        assert!(!text.contains('\u{7}'), "text: {text}");
        assert!(!text.contains('\u{202e}'), "text: {text}");
        assert!(
            text.contains("comment 7 by plusky at 2026-11-22T19:52:58Z: fi…[2Jx…ed\nline…two"),
            "text: {text}"
        );
    }

    #[test]
    fn comments_text_and_json_name_the_diff_anchor() {
        let reference = gitea_reference();
        let mut comment = fixture_comment();
        comment.diff_target = Some("openSUSE:Factory/vim".to_string());
        comment.diff_file = Some("src/vim.c".to_string());
        comment.diff_line = Some(42);
        comment.body = "please fix this".to_string();
        let payload = comments_payload(&reference, &[comment.clone()]).unwrap();
        assert_eq!(
            payload["comments"][0]["diff_target"],
            "openSUSE:Factory/vim"
        );
        assert_eq!(payload["comments"][0]["diff_file"], "src/vim.c");
        assert_eq!(payload["comments"][0]["diff_line"], 42);
        let text = comments_text(&reference, &[comment]);
        assert!(
            text.contains("comment 7 by plusky at 2026-11-22T19:52:58Z on openSUSE:Factory/vim src/vim.c:42: please fix this"),
            "text: {text}"
        );
        // The anchor's target/file are attacker-influenced package
        // names: control and bidi bytes in them are stripped from
        // the text render, while the JSON payload keeps the raw values.
        let mut nasty = fixture_comment();
        nasty.body = "please fix this".to_string();
        nasty.diff_target = Some("open\u{1b}[2JSUSE:Factory/vim".to_string());
        nasty.diff_file = Some("src/vim\u{202e}.c".to_string());
        nasty.diff_line = Some(42);
        let payload = comments_payload(&reference, &[nasty.clone()]).unwrap();
        assert_eq!(
            payload["comments"][0]["diff_target"],
            "open\u{1b}[2JSUSE:Factory/vim"
        );
        assert_eq!(payload["comments"][0]["diff_file"], "src/vim\u{202e}.c");
        let text = comments_text(&reference, &[nasty]);
        assert!(!text.contains('\u{1b}'), "text: {text}");
        assert!(!text.contains('\u{202e}'), "text: {text}");
        assert!(
            text.contains("comment 7 by plusky at 2026-11-22T19:52:58Z on open\u{2026}[2JSUSE:Factory/vim src/vim\u{2026}.c:42: please fix this"),
            "text: {text}"
        );
    }

    fn fixture_staging_coordinates() -> StagingCoordinates {
        StagingCoordinates {
            project: "home:autogits_obs_staging_bot:perl:PR:1305".to_string(),
            package: "perl-Font-TTF".to_string(),
        }
    }

    fn fixture_failed_outcome() -> VerdictOutcome {
        VerdictOutcome {
            verdict: BuildVerdict::Failed,
            line: "FAILED \u{2014} home:autogits_obs_staging_bot:perl:PR:1305/perl-Font-TTF: unresolvable: openSUSE_Factory/x86_64".to_string(),
            green: vec![],
            red: vec![(
                "unresolvable".to_string(),
                "openSUSE_Factory/x86_64".to_string(),
                "nothing provides libfoo".to_string(),
            )],
            pending: vec![],
            pre_existing: vec![],
            not_judged: vec![],
        }
    }

    fn fixture_staging_results() -> BuildResults {
        BuildResults {
            state: Some("abc".to_string()),
            results: vec![BuildResult {
                project: "home:autogits_obs_staging_bot:perl:PR:1305".to_string(),
                repository: "openSUSE_Factory".to_string(),
                arch: "x86_64".to_string(),
                code: "published".to_string(),
                state: "published".to_string(),
                dirty: false,
                details: None,
                statuses: vec![PackageBuildStatus {
                    package: "perl-Font-TTF".to_string(),
                    code: "succeeded".to_string(),
                    details: None,
                }],
            }],
        }
    }

    #[test]
    fn build_status_payload_carries_the_reference_and_verdict() {
        let reference = gitea_reference();
        let status = PrBuildStatus {
            coordinates: fixture_staging_coordinates(),
            outcome: fixture_failed_outcome(),
        };
        let payload = build_status_payload(&reference, &status).unwrap();
        assert_eq!(payload["reference"], "gitea:openSUSE/geectl#122");
        assert_eq!(
            payload["project"],
            "home:autogits_obs_staging_bot:perl:PR:1305"
        );
        assert_eq!(payload["package"], "perl-Font-TTF");
        assert_eq!(payload["verdict"], "FAILED");
        assert_eq!(payload["red"][0]["code"], "unresolvable");
        assert_eq!(payload["red"][0]["label"], "openSUSE_Factory/x86_64");
        assert_eq!(payload["red"][0]["detail"], "nothing provides libfoo");
    }

    #[test]
    fn build_status_text_opens_with_the_reference_and_verdict() {
        let reference = gitea_reference();
        let status = PrBuildStatus {
            coordinates: fixture_staging_coordinates(),
            outcome: fixture_failed_outcome(),
        };
        let text = build_status_text(&reference, &status);
        assert!(
            text.starts_with(
                "build status for gitea:openSUSE/geectl#122 (staging home:autogits_obs_staging_bot:perl:PR:1305/perl-Font-TTF):\nVERDICT: FAILED"
            ),
            "text: {text}"
        );
    }

    #[test]
    fn staging_payload_carries_the_reference_and_matrix() {
        let reference = gitea_reference();
        let staging = PrStaging {
            coordinates: fixture_staging_coordinates(),
            results: fixture_staging_results(),
        };
        let payload = staging_payload(&reference, &staging).unwrap();
        assert_eq!(payload["reference"], "gitea:openSUSE/geectl#122");
        assert_eq!(
            payload["project"],
            "home:autogits_obs_staging_bot:perl:PR:1305"
        );
        assert_eq!(payload["package"], "perl-Font-TTF");
        assert_eq!(payload["results"]["state"], "abc");
        assert_eq!(
            payload["results"]["results"][0]["statuses"][0]["code"],
            "succeeded"
        );
    }

    #[test]
    fn staging_text_opens_with_the_reference_and_table() {
        let reference = gitea_reference();
        let staging = PrStaging {
            coordinates: fixture_staging_coordinates(),
            results: fixture_staging_results(),
        };
        let text = staging_text(&reference, &staging);
        assert!(
            text.starts_with(
                "staging project for gitea:openSUSE/geectl#122: home:autogits_obs_staging_bot:perl:PR:1305/perl-Font-TTF\n"
            ),
            "text: {text}"
        );
        assert!(text.contains("perl-Font-TTF"), "text: {text}");
        assert!(text.contains("succeeded"), "text: {text}");
    }

    #[test]
    fn cancel_json_and_text_agree() {
        let reference = gitea_reference();
        let cancelled = Some(vec!["bob".to_string(), "@probe-team".to_string()]);
        let dry_run = DryRun::new(false);
        let payload = cancel_payload(&reference, &cancelled, &dry_run).unwrap();
        assert_eq!(payload["reference"], "gitea:openSUSE/geectl#122");
        assert_eq!(payload["cancelled"][0], "bob");
        assert_eq!(payload["cancelled"][1], "@probe-team");
        assert_eq!(payload["dry_run"], false);

        let text = cancel_text(&reference, &[], false, &cancelled, &dry_run);
        assert_eq!(
            text,
            "cancelled review requests on gitea:openSUSE/geectl#122: bob, @probe-team"
        );
        let text = cancel_text(&reference, &[], false, &Some(Vec::new()), &dry_run);
        assert_eq!(
            text,
            "no pending review requests to cancel on gitea:openSUSE/geectl#122"
        );

        let dry_run = DryRun::new(true);
        let text = cancel_text(&reference, &["bob".to_string()], false, &None, &dry_run);
        assert_eq!(
            text,
            "dry-run: would cancel the review request of bob on gitea:openSUSE/geectl#122"
        );
        let text = cancel_text(&reference, &[], true, &None, &dry_run);
        assert_eq!(
            text,
            "dry-run: would cancel all pending review requests on gitea:openSUSE/geectl#122"
        );
        let text = cancel_text(&reference, &[], true, &Some(Vec::new()), &dry_run);
        assert_eq!(
            text,
            "no pending review requests to cancel on gitea:openSUSE/geectl#122"
        );
    }

    #[test]
    fn level_act_json_and_text_agree() {
        let reference = gitea_reference();
        let outcome = ActOutcome {
            status: Some(PullRequestStatus::Merged),
            reread_error: None,
        };
        let dry_run = DryRun::new(false);
        let payload = level_act_payload(&reference, &outcome, &dry_run).unwrap();
        assert_eq!(payload["reference"], "gitea:openSUSE/geectl#122");
        assert_eq!(payload["status"], "merged");
        assert_eq!(payload["reread_error"], serde_json::Value::Null);
        assert_eq!(payload["dry_run"], false);
        assert!(payload.get("plan").is_none());

        let text = level_act_text(
            "merge",
            "merged",
            &reference,
            &outcome,
            Some("Merging."),
            &dry_run,
        );
        assert_eq!(
            text,
            "merged gitea:openSUSE/geectl#122 (now merged) — Merging."
        );
    }

    #[test]
    fn level_act_reread_failure_reports_the_landed_act() {
        // The act landed but the status could not be re-read:
        // the payload carries the failure, and the text says the
        // act landed — it never reads as failed.
        let reference = gitea_reference();
        let outcome = ActOutcome {
            status: None,
            reread_error: Some("NetworkError: no canned GET response".to_string()),
        };
        let dry_run = DryRun::new(false);
        let payload = level_act_payload(&reference, &outcome, &dry_run).unwrap();
        assert_eq!(payload["status"], serde_json::Value::Null);
        assert_eq!(
            payload["reread_error"],
            "NetworkError: no canned GET response"
        );

        let text = level_act_text(
            "decline",
            "declined",
            &reference,
            &outcome,
            Some("Not now."),
            &dry_run,
        );
        assert_eq!(
            text,
            "declined gitea:openSUSE/geectl#122, but the status could not be re-read: NetworkError: no canned GET response — Not now."
        );
    }

    #[test]
    fn level_act_dry_run_reports_no_status_and_carries_the_plan() {
        let reference = gitea_reference();
        let dry_run = DryRun::new(true);
        dry_run.allow("merge pull request openSUSE/geectl#122");
        let outcome = ActOutcome {
            status: None,
            reread_error: None,
        };
        let payload = level_act_payload(&reference, &outcome, &dry_run).unwrap();
        assert_eq!(payload["status"], serde_json::Value::Null);
        assert_eq!(payload["reread_error"], serde_json::Value::Null);
        assert_eq!(payload["dry_run"], true);
        assert_eq!(
            payload["plan"][0],
            "[dry-run] would: merge pull request openSUSE/geectl#122"
        );

        let text = level_act_text(
            "decline",
            "declined",
            &reference,
            &outcome,
            Some("Not now."),
            &dry_run,
        );
        assert_eq!(
            text,
            "dry-run: would decline gitea:openSUSE/geectl#122 — Not now."
        );
        let text = level_act_text("reopen", "reopened", &reference, &outcome, None, &dry_run);
        assert_eq!(text, "dry-run: would reopen gitea:openSUSE/geectl#122");
    }

    fn obs_submit_target_fixture() -> SubmitTarget {
        SubmitTarget::Obs(
            SrPayload::new(
                "home:alice",
                "foo",
                "home:devel",
                "foo",
                "Update foo",
                "- Update to 1.1.",
                &[],
            )
            .unwrap(),
        )
    }

    fn gitea_submit_target_fixture() -> SubmitTarget {
        SubmitTarget::Gitea {
            owner: "owner".to_string(),
            repo: "repo".to_string(),
            options: PrCreateOptions::new("feature", "main", "Update foo").unwrap(),
        }
    }

    fn obs_submitted_fixture() -> Submitted {
        Submitted {
            reference: PullRequestRef::Obs(123),
            superseded: vec![PullRequestRef::Obs(122)],
            provenance: None,
            freshness: Some(FreshnessOutcome::Checked),
        }
    }

    fn gitea_submitted_fixture() -> Submitted {
        Submitted {
            reference: PullRequestRef::Gitea {
                owner: "owner".to_string(),
                repo: "repo".to_string(),
                number: 7,
            },
            superseded: vec![],
            provenance: Some(SubmittedProvenance {
                source_repo: "scarabeus_iv/foo".to_string(),
                source_branch: "feature".to_string(),
                base_repo: "owner/repo".to_string(),
                base_branch: "main".to_string(),
                instance: "https://src.opensuse.org".to_string(),
            }),
            freshness: None,
        }
    }

    #[test]
    fn submit_json_and_text_agree() {
        let target = obs_submit_target_fixture();
        let submitted = Some(obs_submitted_fixture());
        let dry_run = DryRun::new(false);
        let payload = submit_payload(&submitted, &dry_run).unwrap();
        assert_eq!(payload["reference"], "obs:123");
        assert_eq!(payload["superseded"][0], "obs:122");
        assert_eq!(payload["dry_run"], false);
        assert_eq!(payload["freshness"], "checked");
        assert!(payload.get("plan").is_none());
        let text = submit_text(&target, &submitted, &dry_run);
        assert_eq!(text, "filed obs:123 (supersedes obs:122)");

        let dry_run = DryRun::new(true);
        dry_run.allow("file a submit request for home:alice/foo to home:devel");
        let payload = submit_payload(&None, &dry_run).unwrap();
        assert_eq!(payload["reference"], serde_json::Value::Null);
        assert_eq!(payload["superseded"], serde_json::Value::Null);
        assert_eq!(payload["dry_run"], true);
        assert_eq!(
            payload["plan"][0],
            "[dry-run] would: file a submit request for home:alice/foo to home:devel"
        );
        let text = submit_text(&target, &None, &dry_run);
        assert_eq!(
            text,
            "dry-run: would file a submit request for home:alice/foo to home:devel"
        );
    }

    #[test]
    fn submit_text_names_a_skipped_freshness_check() {
        // A live OBS filing whose git-backed source could not
        // be freshness-checked says so in the text as well as
        // the payload.
        let target = obs_submit_target_fixture();
        let submitted = Some(Submitted {
            reference: PullRequestRef::Obs(123),
            superseded: vec![PullRequestRef::Obs(122)],
            provenance: None,
            freshness: Some(FreshnessOutcome::SkippedNoToken),
        });
        let dry_run = DryRun::new(false);
        let payload = submit_payload(&submitted, &dry_run).unwrap();
        assert_eq!(payload["freshness"], "skipped_no_token");
        let text = submit_text(&target, &submitted, &dry_run);
        assert_eq!(
            text,
            "filed obs:123 (supersedes obs:122) (freshness check skipped: no Gitea token configured)"
        );
    }

    #[test]
    fn record_submitted_request_records_obs_and_gitea() {
        let (_dir, wc) = git_parts_checkout(None);
        record_submitted_request(&wc.root, &Some(obs_submitted_fixture()));
        assert_eq!(
            working_copy::submitted_request(&wc.root).unwrap(),
            Some(123)
        );
        // A Gitea pull request records its handle for `update`:
        // the OBS record stands alongside it.
        record_submitted_request(&wc.root, &Some(gitea_submitted_fixture()));
        assert_eq!(
            working_copy::submitted_request(&wc.root).unwrap(),
            Some(123)
        );
        assert_eq!(
            working_copy::submitted_pull_request(&wc.root).unwrap(),
            Some(gitea_submitted_fixture().reference)
        );
        // A dry run that filed nothing records nothing.
        record_submitted_request(&wc.root, &None);
        assert_eq!(
            working_copy::submitted_request(&wc.root).unwrap(),
            Some(123)
        );
        assert_eq!(
            working_copy::submitted_pull_request(&wc.root).unwrap(),
            Some(gitea_submitted_fixture().reference)
        );
    }

    #[test]
    fn record_submitted_pull_request_records_gitea_and_ignores_obs() {
        let (_dir, wc) = git_parts_checkout(None);
        record_submitted_pull_request(&wc.root, &Some(gitea_submitted_fixture()));
        let reference = PullRequestRef::Gitea {
            owner: "owner".to_string(),
            repo: "repo".to_string(),
            number: 7,
        };
        assert_eq!(
            working_copy::submitted_pull_request(&wc.root).unwrap(),
            Some(reference.clone())
        );
        // The submit-time provenance lands beside the handle.
        assert_eq!(
            working_copy::submitted_pull_request_provenance(&wc.root).unwrap(),
            gitea_submitted_fixture().provenance
        );
        // An OBS submit request is not a pull request: the
        // earlier record stands.
        record_submitted_pull_request(&wc.root, &Some(obs_submitted_fixture()));
        assert_eq!(
            working_copy::submitted_pull_request(&wc.root).unwrap(),
            Some(reference.clone())
        );
        // A dry run that filed nothing records nothing.
        record_submitted_pull_request(&wc.root, &None);
        assert_eq!(
            working_copy::submitted_pull_request(&wc.root).unwrap(),
            Some(reference)
        );
    }

    #[test]
    fn cleanup_result_json_and_text_agree() {
        let dry_run = DryRun::new(false);
        let (payload, text) =
            cleanup_result("home:alice", "foo", None, None, &[], false, &dry_run).unwrap();
        assert_eq!(payload["recorded"], serde_json::Value::Null);
        assert_eq!(payload["state"], serde_json::Value::Null);
        assert_eq!(payload["roots"], serde_json::json!([]));
        assert_eq!(
            text,
            "project: home:alice package: foo request: none recorded"
        );

        let pending = CleanupRootOutcome {
            root: std::path::PathBuf::from("/cache/build-roots/home%3Aalice/foo/standard-x86_64"),
            entries: None,
            bytes: None,
            status: "pending",
            refused: None,
        };
        let (payload, text) = cleanup_result(
            "home:alice",
            "foo",
            Some(PullRequestRef::Obs(1398492)),
            Some("review"),
            std::slice::from_ref(&pending),
            false,
            &dry_run,
        )
        .unwrap();
        assert_eq!(payload["recorded"], "obs:1398492");
        assert_eq!(payload["state"], "review");
        assert_eq!(payload["roots"][0]["status"], "pending");
        assert_eq!(payload["record_cleared"], false);
        assert_eq!(payload["roots"][0]["entries"], Value::Null);
        assert_eq!(payload["roots"][0]["bytes"], Value::Null);
        assert_eq!(
            text,
            "project: home:alice package: foo request: obs:1398492 state: review\npending /cache/build-roots/home%3Aalice/foo/standard-x86_64 (\u{2014})"
        );

        let wiped = CleanupRootOutcome {
            root: std::path::PathBuf::from("/cache/build-roots/home%3Aalice/foo/standard-x86_64"),
            entries: Some(3),
            bytes: Some(99),
            status: "wiped",
            refused: None,
        };
        let (payload, text) = cleanup_result(
            "home:alice",
            "foo",
            Some(PullRequestRef::Obs(1398492)),
            Some("accepted"),
            std::slice::from_ref(&wiped),
            true,
            &dry_run,
        )
        .unwrap();
        assert_eq!(payload["roots"][0]["status"], "wiped");
        assert_eq!(payload["record_cleared"], true);
        assert_eq!(
            text,
            "project: home:alice package: foo request: obs:1398492 state: accepted\nwiped /cache/build-roots/home%3Aalice/foo/standard-x86_64 (3 entries, 99 bytes)"
        );
    }

    /// A build root for the cleanup tests:
    /// `cache/build-roots/home%3Aalice/foo/standard-<arch>` with a
    /// marker naming the `git_parts_checkout` package. The marker
    /// file name mirrors `local_build::ROOT_MARKER`.
    fn cleanup_root(cache: &std::path::Path) -> std::path::PathBuf {
        let root = cache
            .join("build-roots")
            .join("home%3Aalice")
            .join("foo")
            .join(format!("standard-{}", std::env::consts::ARCH));
        std::fs::create_dir_all(&root).unwrap();
        let marker = RootMarker {
            project: "home:alice".to_string(),
            package: "foo".to_string(),
            repo: "standard".to_string(),
            arch: std::env::consts::ARCH.to_string(),
            flavor: None,
            image_digest: None,
            engine_version: None,
            created_unix: 0,
            last_build_unix: 0,
            last_success_digest: None,
            verified_rpmlist_digest: None,
            invocation: false,
        };
        std::fs::write(
            root.join(".geectl-build-root"),
            serde_json::to_string(&marker).unwrap(),
        )
        .unwrap();
        std::fs::write(root.join("stale-output"), b"stale").unwrap();
        root
    }

    /// A submit-request read for the cleanup tests, in the given
    /// state, from the given source project and package.
    fn cleanup_request_xml_for(state: &str, source_project: &str, source_package: &str) -> String {
        format!(
            "<request id=\"1398492\" creator=\"scarabeus_iv\"><action type=\"submit\"><source project=\"{source_project}\" package=\"{source_package}\" /><target project=\"home:devel\" package=\"foo\" /></action><state name=\"{state}\" who=\"alice\" when=\"2026-11-24T00:00:00Z\" /><description>Update foo</description></request>"
        )
    }

    /// A submit-request read for the cleanup tests, in the given
    /// state, filed from this checkout (home:alice/foo).
    fn cleanup_request_xml(state: &str) -> String {
        cleanup_request_xml_for(state, "home:alice", "foo")
    }

    #[test]
    fn cleanup_with_wipes_roots_and_clears_the_record_on_accept() {
        let (_dir, wc) = git_parts_checkout(None);
        working_copy::record_submitted_request(&wc.root, 1398492).unwrap();
        let cache = tempfile::tempdir().unwrap();
        let root = cleanup_root(cache.path());
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/request/1398492?withhistory=1",
            &cleanup_request_xml("accepted"),
        );
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let cfg = config::Config {
            build_cache_dir: Some(cache.path().to_string_lossy().to_string()),
            ..Default::default()
        };
        let dry_run = DryRun::new(false);
        let (payload, text) = cleanup_with(&client, &cfg, &wc, 1398492, &dry_run).unwrap();
        assert_eq!(payload["state"], "accepted");
        assert_eq!(payload["recorded"], "obs:1398492");
        assert_eq!(payload["roots"][0]["status"], "wiped");
        assert_eq!(payload["record_cleared"], true);
        assert!(text.contains("wiped"));
        assert!(!root.join("stale-output").exists());
        assert_eq!(working_copy::submitted_request(&wc.root).unwrap(), None);
    }

    #[test]
    fn cleanup_with_keeps_roots_and_the_record_while_in_review() {
        let (_dir, wc) = git_parts_checkout(None);
        working_copy::record_submitted_request(&wc.root, 1398492).unwrap();
        let cache = tempfile::tempdir().unwrap();
        let root = cleanup_root(cache.path());
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/request/1398492?withhistory=1",
            &cleanup_request_xml("review"),
        );
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let cfg = config::Config {
            build_cache_dir: Some(cache.path().to_string_lossy().to_string()),
            ..Default::default()
        };
        let dry_run = DryRun::new(false);
        let (payload, text) = cleanup_with(&client, &cfg, &wc, 1398492, &dry_run).unwrap();
        assert_eq!(payload["state"], "review");
        assert_eq!(payload["roots"][0]["status"], "pending");
        assert_eq!(payload["record_cleared"], false);
        assert!(text.contains("pending"));
        assert!(root.join("stale-output").exists());
        assert_eq!(
            working_copy::submitted_request(&wc.root).unwrap(),
            Some(1398492)
        );
    }

    #[test]
    fn cleanup_with_refuses_a_foreign_accepted_request() {
        let (_dir, wc) = git_parts_checkout(None);
        working_copy::record_submitted_request(&wc.root, 1398492).unwrap();
        let cache = tempfile::tempdir().unwrap();
        let root = cleanup_root(cache.path());
        // Accepted, but filed from another checkout: the wipe
        // must not happen and the record must stay.
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/request/1398492?withhistory=1",
            &cleanup_request_xml_for("accepted", "home:bob", "bar"),
        );
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let cfg = config::Config {
            build_cache_dir: Some(cache.path().to_string_lossy().to_string()),
            ..Default::default()
        };
        let dry_run = DryRun::new(false);
        let err = cleanup_with(&client, &cfg, &wc, 1398492, &dry_run).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("not filed from home:alice/foo"));
        assert!(root.join("stale-output").exists());
        assert_eq!(
            working_copy::submitted_request(&wc.root).unwrap(),
            Some(1398492)
        );
    }

    #[test]
    fn cleanup_with_plans_from_the_local_record_in_dry_run() {
        let (_dir, wc) = git_parts_checkout(None);
        working_copy::record_submitted_request(&wc.root, 1398492).unwrap();
        let cache = tempfile::tempdir().unwrap();
        let root = cleanup_root(cache.path());
        // No canned reads: a dry run must not touch the server.
        let http = FakeHttp::new();
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let cfg = config::Config {
            build_cache_dir: Some(cache.path().to_string_lossy().to_string()),
            ..Default::default()
        };
        let dry_run = DryRun::new(true);
        let (payload, text) = cleanup_with(&client, &cfg, &wc, 1398492, &dry_run).unwrap();
        assert_eq!(payload["state"], serde_json::Value::Null);
        assert_eq!(payload["roots"][0]["status"], "planned");
        assert_eq!(payload["dry_run"], true);
        assert!(text.contains("would wipe"));
        assert!(text.contains("request state not read in dry-run"));
        assert!(text.contains("obs:1398492 is accepted"));
        assert!(root.join("stale-output").exists());
        assert_eq!(
            working_copy::submitted_request(&wc.root).unwrap(),
            Some(1398492)
        );
    }

    /// The Gitea pull request the cleanup tests read: number 122
    /// in `openSUSE/geectl`, filed from the fork
    /// `scarabeus_iv/foo` the fixture checkout syncs from — the
    /// shape the submit path files: the head is the fork, the
    /// base the parent — in the given state.
    fn cleanup_pr_json(state: &str, merged: bool) -> String {
        PR_JSON
            .replace("\"state\": \"open\"", &format!("\"state\": \"{state}\""))
            .replace("\"merged\": false", &format!("\"merged\": {merged}"))
            .replace("scarabeusiv/geectl", "scarabeus_iv/foo")
    }

    /// The submit-time provenance matching `cleanup_pr_json`:
    /// the fork and branch the pull request was filed from, the
    /// repo and branch it targets, and the instance it was filed
    /// on.
    fn cleanup_provenance() -> SubmittedProvenance {
        SubmittedProvenance {
            source_repo: "scarabeus_iv/foo".to_string(),
            source_branch: "change-review-state".to_string(),
            base_repo: "openSUSE/geectl".to_string(),
            base_branch: "main".to_string(),
            instance: "https://src.opensuse.org".to_string(),
        }
    }

    /// The same pull request with the fork deleted after the
    /// merge: the head repo is gone, so the head endpoint carries
    /// no repository and the guard falls back to the record.
    fn cleanup_pr_json_deleted_fork() -> String {
        cleanup_pr_json("closed", true).replace(
            "\"repo\": {\"full_name\": \"scarabeus_iv/foo\"}",
            "\"repo\": null",
        )
    }

    /// A fixture checkout whose scmsync URL names the given repo.
    fn gitea_parts_checkout(url: &str) -> (tempfile::TempDir, working_copy::WorkingCopy) {
        let (dir, _wc) = git_parts_checkout(None);
        let root = dir.path();
        assert!(std::process::Command::new("git")
            .current_dir(root)
            .args(["config", "--local", "geectl.scmsync-url", url])
            .output()
            .unwrap()
            .status
            .success());
        let wc = working_copy::open(root).unwrap();
        (dir, wc)
    }

    /// The recorded reference names the repo the pull request
    /// was filed into — the parent — as `submit` records it, not
    /// the fork it was filed from.
    fn cleanup_gitea_reference() -> PullRequestRef {
        PullRequestRef::Gitea {
            owner: "openSUSE".to_string(),
            repo: "geectl".to_string(),
            number: 122,
        }
    }

    #[test]
    fn cleanup_with_gitea_wipes_roots_and_clears_the_record_on_merge() {
        let (_dir, wc) = gitea_parts_checkout("https://src.opensuse.org/scarabeus_iv/foo");
        let reference = cleanup_gitea_reference();
        working_copy::record_submitted_pull_request(
            &wc.root,
            &reference,
            Some(&cleanup_provenance()),
        )
        .unwrap();
        let cache = tempfile::tempdir().unwrap();
        let root = cleanup_root(cache.path());
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                &cleanup_pr_json("closed", true),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                REVIEWS_JSON,
            );
        let gitea = GiteaClient::new(
            &http,
            Credentials::Bearer {
                token: "test-token".to_string(),
            },
        )
        .unwrap();
        let client = PullRequestClient::new(None, Some(&gitea));
        let obs = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let cfg = config::Config {
            build_cache_dir: Some(cache.path().to_string_lossy().to_string()),
            ..Default::default()
        };
        let dry_run = DryRun::new(false);
        let (payload, text) =
            cleanup_with_gitea(&obs, &client, &cfg, &wc, &reference, &dry_run).unwrap();
        assert_eq!(payload["state"], "merged");
        assert_eq!(payload["recorded"], "gitea:openSUSE/geectl#122");
        assert_eq!(payload["roots"][0]["status"], "wiped");
        assert_eq!(payload["record_cleared"], true);
        assert!(text.contains("wiped"));
        assert!(!root.join("stale-output").exists());
        assert_eq!(
            working_copy::submitted_pull_request(&wc.root).unwrap(),
            None
        );
    }

    #[test]
    fn cleanup_with_gitea_matches_provenance_repos_case_insensitively() {
        // Gitea owner/repo names are case-insensitive: a record
        // filed with different casing than the live pull request
        // — and a scmsync URL in yet other casing — still pins
        // the same repos, so the wipe proceeds.
        let (_dir, wc) = gitea_parts_checkout("https://src.opensuse.org/SCARABEUS_IV/Foo");
        let reference = cleanup_gitea_reference();
        let provenance = SubmittedProvenance {
            source_repo: "SCARABEUS_IV/Foo".to_string(),
            base_repo: "OPENSUSE/Geectl".to_string(),
            ..cleanup_provenance()
        };
        working_copy::record_submitted_pull_request(&wc.root, &reference, Some(&provenance))
            .unwrap();
        let cache = tempfile::tempdir().unwrap();
        let root = cleanup_root(cache.path());
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                &cleanup_pr_json("closed", true),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                REVIEWS_JSON,
            );
        let gitea = GiteaClient::new(
            &http,
            Credentials::Bearer {
                token: "test-token".to_string(),
            },
        )
        .unwrap();
        let client = PullRequestClient::new(None, Some(&gitea));
        let obs = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let cfg = config::Config {
            build_cache_dir: Some(cache.path().to_string_lossy().to_string()),
            ..Default::default()
        };
        let dry_run = DryRun::new(false);
        let (payload, _) =
            cleanup_with_gitea(&obs, &client, &cfg, &wc, &reference, &dry_run).unwrap();
        assert_eq!(payload["roots"][0]["status"], "wiped");
        assert!(!root.join("stale-output").exists());
    }

    #[test]
    fn cleanup_with_gitea_wipes_without_a_scmsync_url() {
        let (_dir, wc) = git_parts_checkout(None);
        let reference = cleanup_gitea_reference();
        working_copy::record_submitted_pull_request(
            &wc.root,
            &reference,
            Some(&cleanup_provenance()),
        )
        .unwrap();
        let cache = tempfile::tempdir().unwrap();
        let root = cleanup_root(cache.path());
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                &cleanup_pr_json("closed", true),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                REVIEWS_JSON,
            );
        let gitea = GiteaClient::new(
            &http,
            Credentials::Bearer {
                token: "test-token".to_string(),
            },
        )
        .unwrap();
        let client = PullRequestClient::new(None, Some(&gitea));
        let obs = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let cfg = config::Config {
            build_cache_dir: Some(cache.path().to_string_lossy().to_string()),
            ..Default::default()
        };
        let dry_run = DryRun::new(false);
        let (payload, _) =
            cleanup_with_gitea(&obs, &client, &cfg, &wc, &reference, &dry_run).unwrap();
        assert_eq!(payload["roots"][0]["status"], "wiped");
        assert_eq!(payload["record_cleared"], true);
        assert!(!root.join("stale-output").exists());
    }

    #[test]
    fn cleanup_with_gitea_keeps_roots_and_the_record_while_open() {
        let (_dir, wc) = gitea_parts_checkout("https://src.opensuse.org/scarabeus_iv/foo");
        let reference = cleanup_gitea_reference();
        working_copy::record_submitted_pull_request(
            &wc.root,
            &reference,
            Some(&cleanup_provenance()),
        )
        .unwrap();
        let cache = tempfile::tempdir().unwrap();
        let root = cleanup_root(cache.path());
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                &cleanup_pr_json("open", false),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                REVIEWS_JSON,
            );
        let gitea = GiteaClient::new(
            &http,
            Credentials::Bearer {
                token: "test-token".to_string(),
            },
        )
        .unwrap();
        let client = PullRequestClient::new(None, Some(&gitea));
        let obs = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let cfg = config::Config {
            build_cache_dir: Some(cache.path().to_string_lossy().to_string()),
            ..Default::default()
        };
        let dry_run = DryRun::new(false);
        let (payload, text) =
            cleanup_with_gitea(&obs, &client, &cfg, &wc, &reference, &dry_run).unwrap();
        assert_eq!(payload["state"], "open");
        assert_eq!(payload["roots"][0]["status"], "pending");
        assert_eq!(payload["record_cleared"], false);
        assert!(text.contains("pending"));
        assert!(root.join("stale-output").exists());
        assert_eq!(
            working_copy::submitted_pull_request(&wc.root).unwrap(),
            Some(reference)
        );
    }

    #[test]
    fn cleanup_with_gitea_refuses_a_foreign_merged_pull_request() {
        let (_dir, wc) = gitea_parts_checkout("https://src.opensuse.org/someone/else");
        let reference = cleanup_gitea_reference();
        working_copy::record_submitted_pull_request(
            &wc.root,
            &reference,
            Some(&cleanup_provenance()),
        )
        .unwrap();
        let cache = tempfile::tempdir().unwrap();
        let root = cleanup_root(cache.path());
        // Merged, but filed from another checkout: the wipe must
        // not happen and the record must stay.
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                &cleanup_pr_json("closed", true),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                REVIEWS_JSON,
            );
        let gitea = GiteaClient::new(
            &http,
            Credentials::Bearer {
                token: "test-token".to_string(),
            },
        )
        .unwrap();
        let client = PullRequestClient::new(None, Some(&gitea));
        let obs = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let cfg = config::Config {
            build_cache_dir: Some(cache.path().to_string_lossy().to_string()),
            ..Default::default()
        };
        let dry_run = DryRun::new(false);
        let err = cleanup_with_gitea(&obs, &client, &cfg, &wc, &reference, &dry_run).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("not filed from home:alice/foo"));
        assert!(root.join("stale-output").exists());
        assert_eq!(
            working_copy::submitted_pull_request(&wc.root).unwrap(),
            Some(reference)
        );
    }

    #[test]
    fn cleanup_with_gitea_refuses_when_the_live_head_differs_from_the_record() {
        let (_dir, wc) = gitea_parts_checkout("https://src.opensuse.org/scarabeus_iv/foo");
        let reference = cleanup_gitea_reference();
        // The live pull request's head branch is
        // "change-review-state"; the record claims another.
        let provenance = SubmittedProvenance {
            source_branch: "other-branch".to_string(),
            ..cleanup_provenance()
        };
        working_copy::record_submitted_pull_request(&wc.root, &reference, Some(&provenance))
            .unwrap();
        let cache = tempfile::tempdir().unwrap();
        let root = cleanup_root(cache.path());
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                &cleanup_pr_json("closed", true),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                REVIEWS_JSON,
            );
        let gitea = GiteaClient::new(
            &http,
            Credentials::Bearer {
                token: "test-token".to_string(),
            },
        )
        .unwrap();
        let client = PullRequestClient::new(None, Some(&gitea));
        let obs = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let cfg = config::Config {
            build_cache_dir: Some(cache.path().to_string_lossy().to_string()),
            ..Default::default()
        };
        let dry_run = DryRun::new(false);
        let err = cleanup_with_gitea(&obs, &client, &cfg, &wc, &reference, &dry_run).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("not filed from home:alice/foo"));
        assert!(root.join("stale-output").exists());
        assert_eq!(
            working_copy::submitted_pull_request(&wc.root).unwrap(),
            Some(reference)
        );
    }

    #[test]
    fn cleanup_with_gitea_refuses_a_handle_without_provenance() {
        let (_dir, wc) = gitea_parts_checkout("https://src.opensuse.org/scarabeus_iv/foo");
        let reference = cleanup_gitea_reference();
        // A handle recorded without provenance is unverifiable:
        // it never authorizes a wipe.
        working_copy::record_submitted_pull_request(&wc.root, &reference, None).unwrap();
        let cache = tempfile::tempdir().unwrap();
        let root = cleanup_root(cache.path());
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                &cleanup_pr_json("closed", true),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                REVIEWS_JSON,
            );
        let gitea = GiteaClient::new(
            &http,
            Credentials::Bearer {
                token: "test-token".to_string(),
            },
        )
        .unwrap();
        let client = PullRequestClient::new(None, Some(&gitea));
        let obs = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let cfg = config::Config {
            build_cache_dir: Some(cache.path().to_string_lossy().to_string()),
            ..Default::default()
        };
        let dry_run = DryRun::new(false);
        let err = cleanup_with_gitea(&obs, &client, &cfg, &wc, &reference, &dry_run).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err
            .to_string()
            .contains("carries no submit-time provenance"));
        assert!(root.join("stale-output").exists());
        assert_eq!(
            working_copy::submitted_pull_request(&wc.root).unwrap(),
            Some(reference)
        );
    }

    #[test]
    fn cleanup_with_gitea_refuses_without_provenance_before_any_server_read() {
        // The local provenance check runs before the show: a
        // handle without provenance fails with no server read at
        // all, so there is no show route to answer.
        let (_dir, wc) = gitea_parts_checkout("https://src.opensuse.org/scarabeus_iv/foo");
        let reference = cleanup_gitea_reference();
        working_copy::record_submitted_pull_request(&wc.root, &reference, None).unwrap();
        let cache = tempfile::tempdir().unwrap();
        let root = cleanup_root(cache.path());
        let http = FakeHttp::new();
        let gitea = GiteaClient::new(
            &http,
            Credentials::Bearer {
                token: "test-token".to_string(),
            },
        )
        .unwrap();
        let client = PullRequestClient::new(None, Some(&gitea));
        let obs = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let cfg = config::Config {
            build_cache_dir: Some(cache.path().to_string_lossy().to_string()),
            ..Default::default()
        };
        let dry_run = DryRun::new(false);
        let err = cleanup_with_gitea(&obs, &client, &cfg, &wc, &reference, &dry_run).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err
            .to_string()
            .contains("carries no submit-time provenance"));
        assert!(http.get_calls().is_empty());
        assert!(root.join("stale-output").exists());
    }

    #[test]
    fn cleanup_with_gitea_refuses_a_record_filed_on_another_instance() {
        let (_dir, wc) = gitea_parts_checkout("https://src.opensuse.org/scarabeus_iv/foo");
        let reference = cleanup_gitea_reference();
        let provenance = SubmittedProvenance {
            instance: "https://other.example".to_string(),
            ..cleanup_provenance()
        };
        working_copy::record_submitted_pull_request(&wc.root, &reference, Some(&provenance))
            .unwrap();
        let cache = tempfile::tempdir().unwrap();
        let root = cleanup_root(cache.path());
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                &cleanup_pr_json("closed", true),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                REVIEWS_JSON,
            );
        let gitea = GiteaClient::new(
            &http,
            Credentials::Bearer {
                token: "test-token".to_string(),
            },
        )
        .unwrap();
        let client = PullRequestClient::new(None, Some(&gitea));
        let obs = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let cfg = config::Config {
            build_cache_dir: Some(cache.path().to_string_lossy().to_string()),
            ..Default::default()
        };
        let dry_run = DryRun::new(false);
        let err = cleanup_with_gitea(&obs, &client, &cfg, &wc, &reference, &dry_run).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("filed on another Gitea instance"));
        assert!(root.join("stale-output").exists());
        assert_eq!(
            working_copy::submitted_pull_request(&wc.root).unwrap(),
            Some(reference)
        );
    }

    #[test]
    fn cleanup_with_gitea_refuses_when_the_fork_is_deleted_after_merge() {
        let (_dir, wc) = gitea_parts_checkout("https://src.opensuse.org/scarabeus_iv/foo");
        let reference = cleanup_gitea_reference();
        working_copy::record_submitted_pull_request(
            &wc.root,
            &reference,
            Some(&cleanup_provenance()),
        )
        .unwrap();
        let cache = tempfile::tempdir().unwrap();
        let root = cleanup_root(cache.path());
        // Merged, but the fork is gone: the head repo reads as
        // null, so the live pull request carries no source repo
        // for the provenance pin to check — unverifiable, and the
        // cleanup refuses instead of wiping on the record alone.
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                &cleanup_pr_json_deleted_fork(),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                REVIEWS_JSON,
            );
        let gitea = GiteaClient::new(
            &http,
            Credentials::Bearer {
                token: "test-token".to_string(),
            },
        )
        .unwrap();
        let client = PullRequestClient::new(None, Some(&gitea));
        let obs = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let cfg = config::Config {
            build_cache_dir: Some(cache.path().to_string_lossy().to_string()),
            ..Default::default()
        };
        let dry_run = DryRun::new(false);
        let err = cleanup_with_gitea(&obs, &client, &cfg, &wc, &reference, &dry_run).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("no source repo on the server"));
        assert!(root.join("stale-output").exists());
        assert_eq!(
            working_copy::submitted_pull_request(&wc.root).unwrap(),
            Some(reference)
        );
    }

    #[test]
    fn cleanup_with_gitea_plans_from_the_local_record_in_dry_run() {
        let (_dir, wc) = gitea_parts_checkout("https://src.opensuse.org/scarabeus_iv/foo");
        let reference = cleanup_gitea_reference();
        working_copy::record_submitted_pull_request(
            &wc.root,
            &reference,
            Some(&cleanup_provenance()),
        )
        .unwrap();
        let cache = tempfile::tempdir().unwrap();
        let root = cleanup_root(cache.path());
        // No canned reads: a dry run must not touch the server.
        let http = FakeHttp::new();
        let gitea = GiteaClient::new(
            &http,
            Credentials::Bearer {
                token: "test-token".to_string(),
            },
        )
        .unwrap();
        let client = PullRequestClient::new(None, Some(&gitea));
        let obs = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let cfg = config::Config {
            build_cache_dir: Some(cache.path().to_string_lossy().to_string()),
            ..Default::default()
        };
        let dry_run = DryRun::new(true);
        let (payload, text) =
            cleanup_with_gitea(&obs, &client, &cfg, &wc, &reference, &dry_run).unwrap();
        assert_eq!(payload["state"], serde_json::Value::Null);
        assert_eq!(payload["roots"][0]["status"], "planned");
        assert_eq!(payload["dry_run"], true);
        assert!(text.contains("would wipe"));
        assert!(text.contains("request state not read in dry-run"));
        assert!(text.contains("gitea:openSUSE/geectl#122 is merged"));
        assert!(root.join("stale-output").exists());
        assert_eq!(
            working_copy::submitted_pull_request(&wc.root).unwrap(),
            Some(reference)
        );
    }

    #[test]
    fn submit_gitea_json_and_text_agree() {
        let target = gitea_submit_target_fixture();
        let submitted = Some(gitea_submitted_fixture());
        let dry_run = DryRun::new(false);
        let payload = submit_payload(&submitted, &dry_run).unwrap();
        assert_eq!(payload["reference"], "gitea:owner/repo#7");
        assert_eq!(payload["superseded"], serde_json::json!([]));
        assert_eq!(payload["dry_run"], false);
        assert_eq!(payload["freshness"], serde_json::Value::Null);
        let text = submit_text(&target, &submitted, &dry_run);
        assert_eq!(text, "filed gitea:owner/repo#7");

        let dry_run = DryRun::new(true);
        let text = submit_text(&target, &None, &dry_run);
        assert_eq!(
            text,
            "dry-run: would open a pull request for owner/repo from feature to main"
        );
    }

    /// Gitea submit flags with the required title set and nothing
    /// else: the target and base must default.
    fn gitea_submit_args() -> SubmitArgs {
        SubmitArgs {
            target_project: None,
            target_package: None,
            description: None,
            changes_entry: None,
            cve: Vec::new(),
            without_cleanup: false,
            repo: None,
            head: None,
            base: None,
            title: Some("Update foo".to_string()),
            body: None,
            draft: false,
            allow_missing_factory_dep: Vec::new(),
        }
    }

    /// A git-backed checkout for the submit-parts tests: a repo
    /// with an origin on the default instance and the record
    /// written by hand, like the `origin_repo` tests in the
    /// working-copy layer. The origin need not be reachable —
    /// phase one reads only local state.
    fn git_parts_checkout(
        scmsync_branch: Option<&str>,
    ) -> (tempfile::TempDir, working_copy::WorkingCopy) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .current_dir(root)
                .args(args)
                .output()
                .unwrap()
        };
        assert!(git(&["init", "--quiet", "-b", "main"]).status.success());
        assert!(git(&["config", "--local", "user.name", "geectl"])
            .status
            .success());
        assert!(
            git(&["config", "--local", "user.email", "geectl@localhost"])
                .status
                .success()
        );
        std::fs::write(root.join("foo.spec"), "Name: foo\n").unwrap();
        assert!(git(&["add", "-A"]).status.success());
        assert!(git(&["commit", "--quiet", "--no-verify", "-m", "initial"])
            .status
            .success());
        let head = String::from_utf8(git(&["rev-parse", "HEAD"]).stdout).unwrap();
        let head = head.trim().to_string();
        for (key, value) in [
            (
                "remote.origin.url",
                "https://src.opensuse.org/scarabeus_iv/foo",
            ),
            ("geectl.apiurl", "https://api.opensuse.org"),
            ("geectl.project", "home:alice"),
            ("geectl.package", "foo"),
            ("geectl.backend", "git"),
            ("geectl.base-rev", head.as_str()),
            ("geectl.base-srcmd5", ""),
        ] {
            assert!(git(&["config", "--local", key, value]).status.success());
        }
        if let Some(branch) = scmsync_branch {
            assert!(git(&["config", "--local", "geectl.scmsync-branch", branch])
                .status
                .success());
        }
        let wc = working_copy::open(root).unwrap();
        (dir, wc)
    }

    #[test]
    fn git_submit_parts_defaults_base_from_the_scmsync_branch() {
        let (_dir, wc) = git_parts_checkout(Some("devel"));
        let args = gitea_submit_args();
        let parts =
            git_submit_parts(Some(&wc), &submit_filing(&args), "https://src.opensuse.org").unwrap();
        assert_eq!(parts.repo, None);
        assert_eq!(
            parts.origin,
            Some(("scarabeus_iv".to_string(), "foo".to_string()))
        );
        assert_eq!(parts.head, "main");
        assert_eq!(parts.base.as_deref(), Some("devel"));
        assert_eq!(parts.title, "Update foo");
    }

    #[test]
    fn git_submit_parts_explicit_repo_and_base_pass_through() {
        let (_dir, wc) = git_parts_checkout(Some("devel"));
        let mut args = gitea_submit_args();
        args.repo = Some("pool/foo".to_string());
        args.base = Some("main".to_string());
        let parts =
            git_submit_parts(Some(&wc), &submit_filing(&args), "https://src.opensuse.org").unwrap();
        assert_eq!(parts.repo, Some(("pool".to_string(), "foo".to_string())));
        // Phase one reads the origin even with an explicit `--repo`:
        // phase two qualifies the head with it.
        assert_eq!(
            parts.origin,
            Some(("scarabeus_iv".to_string(), "foo".to_string()))
        );
        assert_eq!(parts.head, "main");
        assert_eq!(parts.base.as_deref(), Some("main"));
    }

    #[test]
    fn git_submit_parts_without_a_working_copy_builds_from_flags() {
        let mut args = gitea_submit_args();
        args.repo = Some("openSUSE/geectl".to_string());
        args.head = Some("scarabeus_iv:main".to_string());
        args.base = Some("main".to_string());
        let parts =
            git_submit_parts(None, &submit_filing(&args), "https://src.opensuse.org").unwrap();
        assert_eq!(
            parts.repo,
            Some(("openSUSE".to_string(), "geectl".to_string()))
        );
        assert!(parts.origin.is_none());
        assert!(parts.fork.is_none());
        assert_eq!(parts.head, "scarabeus_iv:main");
        assert_eq!(parts.base.as_deref(), Some("main"));
    }

    #[test]
    fn git_submit_parts_without_a_working_copy_refuses_a_missing_head() {
        let mut args = gitea_submit_args();
        args.repo = Some("openSUSE/geectl".to_string());
        args.base = Some("main".to_string());
        let err =
            git_submit_parts(None, &submit_filing(&args), "https://src.opensuse.org").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("--head is required"));
    }

    #[test]
    fn git_submit_parts_without_a_working_copy_refuses_a_bare_head() {
        let mut args = gitea_submit_args();
        args.repo = Some("openSUSE/geectl".to_string());
        args.head = Some("main".to_string());
        args.base = Some("main".to_string());
        let err =
            git_submit_parts(None, &submit_filing(&args), "https://src.opensuse.org").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("bare --head"));
    }

    #[test]
    fn git_submit_parts_without_a_working_copy_refuses_a_missing_base() {
        let mut args = gitea_submit_args();
        args.repo = Some("openSUSE/geectl".to_string());
        args.head = Some("scarabeus_iv:main".to_string());
        let err =
            git_submit_parts(None, &submit_filing(&args), "https://src.opensuse.org").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("--base is required"));
    }

    #[test]
    fn git_submit_parts_without_a_working_copy_refuses_a_factory_base() {
        let mut args = gitea_submit_args();
        args.repo = Some("openSUSE/geectl".to_string());
        args.head = Some("scarabeus_iv:main".to_string());
        args.base = Some("factory".to_string());
        let err =
            git_submit_parts(None, &submit_filing(&args), "https://src.opensuse.org").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err
            .to_string()
            .contains("the factory branch does not take pull requests"));
    }

    #[test]
    fn git_submit_parts_without_a_working_copy_refuses_an_obs_flag() {
        let mut args = gitea_submit_args();
        args.repo = Some("openSUSE/geectl".to_string());
        args.head = Some("scarabeus_iv:main".to_string());
        args.base = Some("main".to_string());
        args.target_project = Some("openSUSE:Factory".to_string());
        let err =
            git_submit_parts(None, &submit_filing(&args), "https://src.opensuse.org").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(err.to_string().contains("--target-project"));
    }

    #[test]
    fn submit_has_complete_git_flags_needs_all_three() {
        let mut args = gitea_submit_args();
        assert!(!submit_has_complete_git_flags(&submit_filing(&args)));
        args.repo = Some("pool/foo".to_string());
        assert!(!submit_has_complete_git_flags(&submit_filing(&args)));
        args.head = Some("someone:branch".to_string());
        assert!(!submit_has_complete_git_flags(&submit_filing(&args)));
        args.base = Some("leap-16.0".to_string());
        assert!(submit_has_complete_git_flags(&submit_filing(&args)));
    }

    #[test]
    fn git_submit_parts_refuses_an_explicit_factory_base() {
        let (_dir, wc) = git_parts_checkout(None);
        let mut args = gitea_submit_args();
        args.base = Some("factory".to_string());
        let err = git_submit_parts(Some(&wc), &submit_filing(&args), "https://src.opensuse.org")
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string()
                .contains("the factory branch does not take pull requests"),
            "err: {err}"
        );
        assert!(
            err.to_string().contains("pull-request submit"),
            "err: {err}"
        );
    }

    #[test]
    fn git_submit_parts_refuses_a_factory_base_case_insensitively() {
        let (_dir, wc) = git_parts_checkout(None);
        let mut args = gitea_submit_args();
        args.base = Some("Factory".to_string());
        let err = git_submit_parts(Some(&wc), &submit_filing(&args), "https://src.opensuse.org")
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string()
                .contains("the factory branch does not take pull requests"),
            "err: {err}"
        );
    }

    #[test]
    fn git_submit_parts_refuses_a_factory_scmsync_branch() {
        let (_dir, wc) = git_parts_checkout(Some("factory"));
        let args = gitea_submit_args();
        let err = git_submit_parts(Some(&wc), &submit_filing(&args), "https://src.opensuse.org")
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string()
                .contains("the factory branch does not take pull requests"),
            "err: {err}"
        );
    }

    #[test]
    fn git_submit_parts_requires_a_title() {
        let (_dir, wc) = git_parts_checkout(None);
        let mut args = gitea_submit_args();
        args.title = None;
        let err = git_submit_parts(Some(&wc), &submit_filing(&args), "https://src.opensuse.org")
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("--title is required"),
            "err: {err}"
        );
    }

    #[test]
    fn git_submit_parts_without_a_base_leaves_it_for_phase_two() {
        let (_dir, wc) = git_parts_checkout(None);
        let args = gitea_submit_args();
        let parts =
            git_submit_parts(Some(&wc), &submit_filing(&args), "https://src.opensuse.org").unwrap();
        assert_eq!(parts.base, None);
    }

    /// Set one local git config key in a parts checkout.
    fn git_parts_config(dir: &tempfile::TempDir, key: &str, value: &str) {
        assert!(std::process::Command::new("git")
            .current_dir(dir.path())
            .args(["config", "--local", key, value])
            .output()
            .unwrap()
            .status
            .success());
    }

    #[test]
    fn git_submit_parts_reads_the_fork_remote() {
        let (dir, wc) = git_parts_checkout(None);
        git_parts_config(
            &dir,
            "remote.fork.url",
            "https://src.opensuse.org/scarabeus_iv/foo",
        );
        let args = gitea_submit_args();
        let parts =
            git_submit_parts(Some(&wc), &submit_filing(&args), "https://src.opensuse.org").unwrap();
        assert_eq!(
            parts.fork,
            Some(("scarabeus_iv".to_string(), "foo".to_string()))
        );
    }

    /// A read-only HTTP fake for the phase-two resolve tests:
    /// canned GET bodies by URL, every mutation refused — resolve
    /// only reads. The lib's `FakeHttp` cannot serve here: it is
    /// `pub(crate)` to the library, and the CLI is the binary.
    struct ResolveHttp {
        gets: std::collections::HashMap<String, String>,
    }

    impl ResolveHttp {
        fn with_get(url: &str, body: &str) -> Self {
            ResolveHttp {
                gets: std::collections::HashMap::from([(url.to_string(), body.to_string())]),
            }
        }

        fn and_get(mut self, url: &str, body: &str) -> Self {
            self.gets.insert(url.to_string(), body.to_string());
            self
        }
    }

    /// Refuse a mutation the read-only resolve fake never serves.
    fn refused(op: &str) -> GeectlError {
        GeectlError::new(
            ErrorKind::InternalError,
            format!("test fake does not implement {op}"),
        )
    }

    impl HttpClient for ResolveHttp {
        fn get(&self, url: &str) -> Result<String, GeectlError> {
            self.get_with(url, &Credentials::None)
        }

        fn get_with(&self, url: &str, _credentials: &Credentials) -> Result<String, GeectlError> {
            self.gets.get(url).cloned().ok_or_else(|| {
                GeectlError::new(ErrorKind::InternalError, format!("no canned GET for {url}"))
            })
        }

        fn post(
            &self,
            _url: &str,
            _body: &str,
            _credentials: &Credentials,
        ) -> Result<String, GeectlError> {
            Err(refused("post"))
        }

        fn post_json(&self, _url: &str, _body: &str) -> Result<String, GeectlError> {
            Err(refused("post_json"))
        }

        fn post_json_with(
            &self,
            _url: &str,
            _body: &str,
            _credentials: &Credentials,
        ) -> Result<String, GeectlError> {
            Err(refused("post_json_with"))
        }

        fn put_json_with(
            &self,
            _url: &str,
            _body: &str,
            _credentials: &Credentials,
        ) -> Result<String, GeectlError> {
            Err(refused("put_json_with"))
        }

        fn patch_json_with(
            &self,
            _url: &str,
            _body: &str,
            _credentials: &Credentials,
        ) -> Result<String, GeectlError> {
            Err(refused("patch_json_with"))
        }

        fn post_text(
            &self,
            _url: &str,
            _body: &str,
            _credentials: &Credentials,
        ) -> Result<String, GeectlError> {
            Err(refused("post_text"))
        }

        fn put(
            &self,
            _url: &str,
            _body: &str,
            _credentials: &Credentials,
        ) -> Result<String, GeectlError> {
            Err(refused("put"))
        }

        fn put_file(
            &self,
            _url: &str,
            _body: &str,
            _credentials: &Credentials,
        ) -> Result<String, GeectlError> {
            Err(refused("put_file"))
        }

        fn delete(&self, _url: &str, _credentials: &Credentials) -> Result<String, GeectlError> {
            Err(refused("delete"))
        }

        fn delete_json_with(
            &self,
            _url: &str,
            _body: &str,
            _credentials: &Credentials,
        ) -> Result<String, GeectlError> {
            Err(refused("delete_json_with"))
        }
    }

    /// A repo JSON body, shaped like Gitea answers, with the given
    /// default branch and parent: the `submit_repo_json` shape from
    /// the working-copy tests, which the binary crate cannot import.
    fn resolve_repo_json(
        owner: &str,
        name: &str,
        default_branch: &str,
        parent: Option<(&str, &str)>,
    ) -> String {
        let parent_json = match parent {
            Some((parent_owner, parent_name)) => format!(
                r#"{{"owner": {{"login": "{parent_owner}"}}, "name": "{parent_name}", "full_name": "{parent_owner}/{parent_name}"}}"#
            ),
            None => "null".to_string(),
        };
        format!(
            r#"{{"owner": {{"login": "{owner}"}}, "name": "{name}", "full_name": "{owner}/{name}", "parent": {parent_json}, "default_branch": "{default_branch}", "private": false, "clone_url": "https://src.opensuse.org/{owner}/{name}.git", "ssh_url": "gitea@src.opensuse.org:{owner}/{name}.git"}}"#
        )
    }

    fn resolve_gitea_client(http: &ResolveHttp) -> GiteaClient<'_> {
        GiteaClient::with_base(
            http,
            "https://src.opensuse.org",
            Credentials::Bearer {
                token: "token".to_string(),
            },
        )
        .unwrap()
    }

    #[test]
    fn resolve_git_submit_target_explicit_repo_defaults_base_from_the_target() {
        let (_dir, wc) = git_parts_checkout(None);
        let mut args = gitea_submit_args();
        args.repo = Some("pool/repo".to_string());
        let parts =
            git_submit_parts(Some(&wc), &submit_filing(&args), "https://src.opensuse.org").unwrap();
        let http = ResolveHttp::with_get(
            "https://src.opensuse.org/api/v1/repos/pool/repo",
            &resolve_repo_json("pool", "repo", "devel", None),
        );
        let gitea = resolve_gitea_client(&http);
        let target = resolve_git_submit_target(parts, &gitea).unwrap();
        match target {
            SubmitTarget::Gitea {
                owner,
                repo,
                options,
            } => {
                assert_eq!(owner, "pool");
                assert_eq!(repo, "repo");
                // The target is not the origin repo, so the head is
                // qualified with the fork owner.
                assert_eq!(options.head, "scarabeus_iv:main");
                assert_eq!(options.base, "devel");
            }
            SubmitTarget::Obs(_) => panic!("expected a Gitea target"),
        }
    }

    #[test]
    fn resolve_git_submit_target_refuses_an_explicit_target_whose_default_is_factory() {
        let (_dir, wc) = git_parts_checkout(None);
        let mut args = gitea_submit_args();
        args.repo = Some("pool/repo".to_string());
        let parts =
            git_submit_parts(Some(&wc), &submit_filing(&args), "https://src.opensuse.org").unwrap();
        let http = ResolveHttp::with_get(
            "https://src.opensuse.org/api/v1/repos/pool/repo",
            &resolve_repo_json("pool", "repo", "Factory", None),
        );
        let gitea = resolve_gitea_client(&http);
        let err = resolve_git_submit_target(parts, &gitea).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string()
                .contains("the factory branch does not take pull requests"),
            "err: {err}"
        );
    }

    #[test]
    fn resolve_git_submit_target_refuses_a_defaulted_target_whose_default_is_factory() {
        let (_dir, wc) = git_parts_checkout(None);
        let args = gitea_submit_args();
        let parts =
            git_submit_parts(Some(&wc), &submit_filing(&args), "https://src.opensuse.org").unwrap();
        let http = ResolveHttp::with_get(
            "https://src.opensuse.org/api/v1/repos/scarabeus_iv/foo",
            &resolve_repo_json("scarabeus_iv", "foo", "main", Some(("pool", "foo"))),
        )
        .and_get(
            "https://src.opensuse.org/api/v1/repos/pool/foo",
            &resolve_repo_json("pool", "foo", "factory", None),
        );
        let gitea = resolve_gitea_client(&http);
        let err = resolve_git_submit_target(parts, &gitea).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string()
                .contains("the factory branch does not take pull requests"),
            "err: {err}"
        );
    }

    #[test]
    fn resolve_git_submit_target_defaults_to_the_parent_and_qualifies_the_head() {
        let (_dir, wc) = git_parts_checkout(None);
        let args = gitea_submit_args();
        let parts =
            git_submit_parts(Some(&wc), &submit_filing(&args), "https://src.opensuse.org").unwrap();
        let http = ResolveHttp::with_get(
            "https://src.opensuse.org/api/v1/repos/scarabeus_iv/foo",
            &resolve_repo_json("scarabeus_iv", "foo", "main", Some(("pool", "foo"))),
        )
        .and_get(
            "https://src.opensuse.org/api/v1/repos/pool/foo",
            &resolve_repo_json("pool", "foo", "devel", None),
        );
        let gitea = resolve_gitea_client(&http);
        let target = resolve_git_submit_target(parts, &gitea).unwrap();
        match target {
            SubmitTarget::Gitea {
                owner,
                repo,
                options,
            } => {
                assert_eq!(owner, "pool");
                assert_eq!(repo, "foo");
                assert_eq!(options.head, "scarabeus_iv:main");
                assert_eq!(options.base, "devel");
            }
            SubmitTarget::Obs(_) => panic!("expected a Gitea target"),
        }
    }

    #[test]
    fn resolve_git_submit_target_into_the_origin_keeps_a_bare_head() {
        let (_dir, wc) = git_parts_checkout(None);
        let mut args = gitea_submit_args();
        args.repo = Some("scarabeus_iv/foo".to_string());
        let parts =
            git_submit_parts(Some(&wc), &submit_filing(&args), "https://src.opensuse.org").unwrap();
        let http = ResolveHttp::with_get(
            "https://src.opensuse.org/api/v1/repos/scarabeus_iv/foo",
            &resolve_repo_json("scarabeus_iv", "foo", "devel", Some(("pool", "foo"))),
        );
        let gitea = resolve_gitea_client(&http);
        let target = resolve_git_submit_target(parts, &gitea).unwrap();
        match target {
            SubmitTarget::Gitea {
                owner,
                repo,
                options,
            } => {
                assert_eq!(owner, "scarabeus_iv");
                assert_eq!(repo, "foo");
                assert_eq!(options.head, "main");
                assert_eq!(options.base, "devel");
            }
            SubmitTarget::Obs(_) => panic!("expected a Gitea target"),
        }
    }

    #[test]
    fn resolve_git_submit_target_from_the_pool_qualifies_the_head_with_the_fork_owner() {
        // The checkout files from the target repo itself: origin
        // is pool/foo, and the head lives on the fork remote.
        let (dir, wc) = git_parts_checkout(None);
        git_parts_config(
            &dir,
            "remote.origin.url",
            "https://src.opensuse.org/pool/foo",
        );
        git_parts_config(
            &dir,
            "remote.fork.url",
            "https://src.opensuse.org/scarabeus_iv/foo",
        );
        let mut args = gitea_submit_args();
        args.repo = Some("pool/foo".to_string());
        let parts =
            git_submit_parts(Some(&wc), &submit_filing(&args), "https://src.opensuse.org").unwrap();
        let http = ResolveHttp::with_get(
            "https://src.opensuse.org/api/v1/repos/pool/foo",
            &resolve_repo_json("pool", "foo", "devel", None),
        );
        let gitea = resolve_gitea_client(&http);
        let target = resolve_git_submit_target(parts, &gitea).unwrap();
        match target {
            SubmitTarget::Gitea {
                owner,
                repo,
                options,
            } => {
                assert_eq!(owner, "pool");
                assert_eq!(repo, "foo");
                assert_eq!(options.head, "scarabeus_iv:main");
                assert_eq!(options.base, "devel");
            }
            SubmitTarget::Obs(_) => panic!("expected a Gitea target"),
        }
    }

    #[test]
    fn resolve_git_submit_target_from_the_pool_without_a_fork_keeps_a_bare_head() {
        // Resolve alone leaves the head bare — it does not refuse;
        // the refusal happens in verification
        // (`refuse_not_submittable_git_refuses_a_pool_checkout_without_a_fork_remote`).
        // This test pins that split, not the fix.
        let (dir, wc) = git_parts_checkout(None);
        git_parts_config(
            &dir,
            "remote.origin.url",
            "https://src.opensuse.org/pool/foo",
        );
        let mut args = gitea_submit_args();
        args.repo = Some("pool/foo".to_string());
        let parts =
            git_submit_parts(Some(&wc), &submit_filing(&args), "https://src.opensuse.org").unwrap();
        let http = ResolveHttp::with_get(
            "https://src.opensuse.org/api/v1/repos/pool/foo",
            &resolve_repo_json("pool", "foo", "devel", None),
        );
        let gitea = resolve_gitea_client(&http);
        let target = resolve_git_submit_target(parts, &gitea).unwrap();
        match target {
            SubmitTarget::Gitea { options, .. } => {
                assert_eq!(options.head, "main");
            }
            SubmitTarget::Obs(_) => panic!("expected a Gitea target"),
        }
    }

    #[test]
    fn resolve_git_submit_target_keeps_an_already_qualified_head() {
        let (_dir, wc) = git_parts_checkout(None);
        let mut args = gitea_submit_args();
        args.repo = Some("pool/repo".to_string());
        args.head = Some("other:feature".to_string());
        let parts =
            git_submit_parts(Some(&wc), &submit_filing(&args), "https://src.opensuse.org").unwrap();
        let http = ResolveHttp::with_get(
            "https://src.opensuse.org/api/v1/repos/pool/repo",
            &resolve_repo_json("pool", "repo", "devel", None),
        );
        let gitea = resolve_gitea_client(&http);
        let target = resolve_git_submit_target(parts, &gitea).unwrap();
        match target {
            SubmitTarget::Gitea { options, .. } => {
                assert_eq!(options.head, "other:feature");
            }
            SubmitTarget::Obs(_) => panic!("expected a Gitea target"),
        }
    }

    #[test]
    fn old_comment_spellings_still_parse() {
        use clap::FromArgMatches;
        let command = PullRequestCommand::augment_subcommands(clap::Command::new("pull-request"));
        let matches = command
            .clone()
            .try_get_matches_from(["pull-request", "merge", "obs:1", "--message", "done"])
            .unwrap();
        assert!(matches!(
            PullRequestCommand::from_arg_matches(&matches).unwrap(),
            PullRequestCommand::Merge(MergeArgs {
                message: Some(_),
                ..
            })
        ));
        let matches = command
            .clone()
            .try_get_matches_from([
                "pull-request",
                "approve",
                "obs:1",
                "--message",
                "looks good",
            ])
            .unwrap();
        assert!(matches!(
            PullRequestCommand::from_arg_matches(&matches).unwrap(),
            PullRequestCommand::Approve(ReviewActArgs {
                message: Some(_),
                ..
            })
        ));
        let matches = command
            .clone()
            .try_get_matches_from(["pull-request", "decline", "obs:1", "--message", "not yet"])
            .unwrap();
        assert!(matches!(
            PullRequestCommand::from_arg_matches(&matches).unwrap(),
            PullRequestCommand::Decline(LevelCommentArgs {
                message: Some(_),
                ..
            })
        ));
        let matches = command
            .try_get_matches_from(["pull-request", "comment", "obs:1", "--body", "noted"])
            .unwrap();
        assert!(matches!(
            PullRequestCommand::from_arg_matches(&matches).unwrap(),
            PullRequestCommand::Comment(CommentArgs { body, .. }) if body == "noted"
        ));
    }

    #[test]
    fn merge_and_submit_accept_allow_missing_factory_dep() {
        use clap::FromArgMatches;
        let command = PullRequestCommand::augment_subcommands(clap::Command::new("pull-request"));
        let matches = command
            .clone()
            .try_get_matches_from([
                "pull-request",
                "merge",
                "obs:1",
                "--allow-missing-factory-dep",
                "baz",
            ])
            .unwrap();
        assert!(matches!(
            PullRequestCommand::from_arg_matches(&matches).unwrap(),
            PullRequestCommand::Merge(MergeArgs {
                allow_missing_factory_dep,
                ..
            }) if allow_missing_factory_dep == vec!["baz".to_string()]
        ));
        let matches = command
            .clone()
            .try_get_matches_from([
                "pull-request",
                "submit",
                "--allow-missing-factory-dep",
                "baz",
            ])
            .unwrap();
        assert!(matches!(
            PullRequestCommand::from_arg_matches(&matches).unwrap(),
            PullRequestCommand::Submit(SubmitArgs {
                allow_missing_factory_dep,
                ..
            }) if allow_missing_factory_dep == vec!["baz".to_string()]
        ));
    }
}
