//! Unified pull requests: one interface for an OBS submit request and a
//! Gitea pull request.
//!
//! A pull request is named by a backend-neutral handle
//! ([`PullRequestRef`]) and read as one shape ([`PullRequest`]) on both
//! backends, with a unified status ([`PullRequestStatus`]). This module
//! carries the handle, the shapes, and the status mappings.

use crate::auth::{Credentials, OBS_CREDENTIALS_HINT};
use crate::debug::{strip_terminal_controls, Debug};
use crate::error::{ErrorKind, GeectlError};
use crate::gitea::{
    looks_like_commit_sha, parse_gitea_repo, parse_scmsync_url, validate_gitea_base,
    validate_gitea_name, GiteaClient, GiteaComment, GiteaIssue, GiteaMergeMethod, GiteaPullRequest,
    GiteaPullRequestRef, GiteaPullRequestState, GiteaRepository, GiteaReview, GiteaReviewEvent,
    PrCreateOptions, ScmsyncUrl,
};
use crate::obs::request::{
    validate_comment_body_and_parent, validate_request_id, AcceptCleanup, AcceptCleanupOutcome,
    ForwardActionResult, ForwardResult, Request, RequestAction, RequestSearch, RequestState,
    ReviewState, ReviewTarget,
};
use crate::obs::{
    BuildResults, CveId, DryRun, ForwardLine, FreshnessOutcome, InstanceBuildResults,
    MaintenanceIncidentPayload, ObsClient, ResultsQuery, ScmHead, ScmHeadResolver, SrFiling,
    SrPayload, VerdictOutcome, VerdictScope,
};
use crate::obs_name::valid_obs_name;
use crate::text::has_visible_content;
use crate::working_copy::{
    current_branch, origin_repo, refuse_not_submittable_git, refuse_not_submittable_obs,
    unverifiable_without_token, Backend, GitTargetVerification, GiteaAuth, WorkingCopy,
};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::Path;
use std::str::FromStr;

/// A pull request, named by a backend-neutral handle. The backend kind is
/// the variant; the id is the payload. An OBS request id is globally
/// unique; a Gitea PR number is unique per repo, so the Gitea variant
/// carries the repo with it. The handle carries no host: the configured
/// instance supplies it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub enum PullRequestRef {
    /// An OBS submit request, by its number.
    Obs(u64),
    /// A Gitea pull request, by repo and number on the configured instance.
    Gitea {
        /// The repo owner.
        owner: String,
        /// The repo name.
        repo: String,
        /// The pull request number.
        number: u64,
    },
}

impl fmt::Display for PullRequestRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PullRequestRef::Obs(id) => write!(f, "obs:{id}"),
            PullRequestRef::Gitea {
                owner,
                repo,
                number,
            } => write!(f, "gitea:{owner}/{repo}#{number}"),
        }
    }
}

impl From<PullRequestRef> for String {
    fn from(value: PullRequestRef) -> Self {
        value.to_string()
    }
}

impl FromStr for PullRequestRef {
    type Err = GeectlError;

    /// Parse the one text form: `obs:<id>` or
    /// `gitea:<owner>/<repo>#<number>`. Anything else is an invalid
    /// input naming the handle.
    fn from_str(input: &str) -> Result<Self, Self::Err> {
        if let Some(id) = input.strip_prefix("obs:") {
            return Ok(PullRequestRef::Obs(validate_request_id(id)?));
        }
        if let Some(rest) = input.strip_prefix("gitea:") {
            let (repo_part, number) = rest.split_once('#').ok_or_else(|| {
                GeectlError::new(
                    ErrorKind::InvalidInput,
                    format!("invalid pull-request handle: {input:?}"),
                )
            })?;
            let (owner, repo) = repo_part.split_once('/').ok_or_else(|| {
                GeectlError::new(
                    ErrorKind::InvalidInput,
                    format!("invalid pull-request handle: {input:?}"),
                )
            })?;
            validate_gitea_name(owner, "owner")?;
            validate_gitea_name(repo, "repo")?;
            let number = validate_request_id(number).map_err(|_| {
                GeectlError::new(
                    ErrorKind::InvalidInput,
                    format!("invalid Gitea pull-request number: {number:?}"),
                )
            })?;
            return Ok(PullRequestRef::Gitea {
                owner: owner.to_string(),
                repo: repo.to_string(),
                number,
            });
        }
        Err(GeectlError::new(
            ErrorKind::InvalidInput,
            format!("invalid pull-request handle: {input:?}"),
        ))
    }
}

impl TryFrom<String> for PullRequestRef {
    type Error = GeectlError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

/// The unified state of a pull request: the union of both backends'
/// states. A Gitea close carries no recorded outcome, so it reads as
/// `Closed`, never as `Declined` or `Withdrawn`: the decline and the
/// withdrawal are different operations with different OBS mappings, and
/// the Gitea side records neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullRequestStatus {
    /// Open for review: OBS `new`/`review`, Gitea `open`.
    Open,
    /// Landed: OBS `accepted`, Gitea closed and merged.
    Merged,
    /// Refused: OBS `declined`. Gitea has no PR state for this.
    Declined,
    /// Withdrawn by its creator: OBS `revoked`. Gitea has no PR state
    /// for this.
    Withdrawn,
    /// Closed without merging: Gitea closed, not merged. OBS has
    /// no closed state: its declined requests read as `declined`,
    /// so OBS never returns `closed`.
    Closed,
    /// Replaced by a newer request: OBS `superseded`. Gitea has no
    /// PR state for this.
    Superseded,
    /// Deleted: OBS `deleted`. Gitea has no PR state for this.
    Deleted,
}

impl PullRequestStatus {
    /// The lowercase spelling of this state, as it appears in JSON and
    /// in `--state` filters.
    pub fn as_str(&self) -> &'static str {
        match self {
            PullRequestStatus::Open => "open",
            PullRequestStatus::Merged => "merged",
            PullRequestStatus::Declined => "declined",
            PullRequestStatus::Withdrawn => "withdrawn",
            PullRequestStatus::Closed => "closed",
            PullRequestStatus::Superseded => "superseded",
            PullRequestStatus::Deleted => "deleted",
        }
    }

    /// The unified state of a Gitea pull request: `state` is the wire
    /// `state` (`open`/`closed`), `merged` the wire `merged` flag. An
    /// unknown wire state is a server error naming the state.
    pub fn from_gitea(state: &str, merged: bool) -> Result<Self, GeectlError> {
        match (state, merged) {
            ("open", _) => Ok(PullRequestStatus::Open),
            ("closed", true) => Ok(PullRequestStatus::Merged),
            ("closed", false) => Ok(PullRequestStatus::Closed),
            _ => Err(GeectlError::new(
                ErrorKind::ServerError,
                format!("unknown Gitea pull-request state: {state:?}"),
            )),
        }
    }
}

impl FromStr for PullRequestStatus {
    type Err = GeectlError;

    /// Parse the lowercase spelling (`open`, `merged`, …). Anything
    /// else is an invalid input naming the state.
    fn from_str(input: &str) -> Result<Self, Self::Err> {
        match input {
            "open" => Ok(PullRequestStatus::Open),
            "merged" => Ok(PullRequestStatus::Merged),
            "declined" => Ok(PullRequestStatus::Declined),
            "withdrawn" => Ok(PullRequestStatus::Withdrawn),
            "closed" => Ok(PullRequestStatus::Closed),
            "superseded" => Ok(PullRequestStatus::Superseded),
            "deleted" => Ok(PullRequestStatus::Deleted),
            _ => Err(GeectlError::new(
                ErrorKind::InvalidInput,
                format!("unknown pull-request state: {input:?}"),
            )),
        }
    }
}

/// Which backend a pull-request operation runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PullRequestBackend {
    /// OBS submit requests.
    Obs,
    /// Gitea pull requests.
    Gitea,
}

impl PullRequestBackend {
    /// The lowercase spelling of this backend, as it appears in
    /// `--backend` filters.
    pub fn as_str(&self) -> &'static str {
        match self {
            PullRequestBackend::Obs => "obs",
            PullRequestBackend::Gitea => "gitea",
        }
    }
}

impl FromStr for PullRequestBackend {
    type Err = GeectlError;

    /// Parse the lowercase spelling (`obs`, `gitea`). Anything else
    /// is an invalid input naming the backend.
    fn from_str(input: &str) -> Result<Self, Self::Err> {
        match input {
            "obs" => Ok(PullRequestBackend::Obs),
            "gitea" => Ok(PullRequestBackend::Gitea),
            _ => Err(GeectlError::new(
                ErrorKind::InvalidInput,
                format!("unknown pull-request backend: {input:?}"),
            )),
        }
    }
}

impl From<RequestState> for PullRequestStatus {
    fn from(state: RequestState) -> Self {
        match state {
            RequestState::New | RequestState::Review => PullRequestStatus::Open,
            RequestState::Accepted => PullRequestStatus::Merged,
            RequestState::Declined => PullRequestStatus::Declined,
            RequestState::Revoked => PullRequestStatus::Withdrawn,
            RequestState::Superseded => PullRequestStatus::Superseded,
            RequestState::Deleted => PullRequestStatus::Deleted,
        }
    }
}

/// One review on a pull request: the union of the per-review states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpinionState {
    /// Asked for; nobody has acted on it yet.
    Asked,
    /// Approved by the reviewer.
    Approved,
    /// Changes requested by the reviewer.
    ChangesRequested,
    /// A comment review, with no approval verdict.
    Commented,
    /// Dismissed by a maintainer.
    Dismissed,
    /// Superseded by a newer review of the same target.
    Superseded,
    /// The reviewer was removed, so the review no longer applies.
    Obsolete,
}

impl OpinionState {
    /// The lowercase spelling of this state, as it appears in JSON.
    pub fn as_str(&self) -> &'static str {
        match self {
            OpinionState::Asked => "asked",
            OpinionState::Approved => "approved",
            OpinionState::ChangesRequested => "changes_requested",
            OpinionState::Commented => "commented",
            OpinionState::Dismissed => "dismissed",
            OpinionState::Superseded => "superseded",
            OpinionState::Obsolete => "obsolete",
        }
    }

    /// The unified state of a Gitea review: `state` is the wire `state`,
    /// `dismissed` the wire `dismissed` flag. A dismissed review reads
    /// as `Dismissed` whatever its state was. A requested review
    /// (`REQUEST_REVIEW`) is an outstanding ask, so it reads as `Asked`.
    /// An unknown wire state is a server error naming the state.
    pub fn from_gitea(state: &str, dismissed: bool) -> Result<Self, GeectlError> {
        if dismissed {
            return Ok(OpinionState::Dismissed);
        }
        match state {
            "PENDING" | "REQUEST_REVIEW" => Ok(OpinionState::Asked),
            "APPROVED" => Ok(OpinionState::Approved),
            "REQUEST_CHANGES" => Ok(OpinionState::ChangesRequested),
            "COMMENT" => Ok(OpinionState::Commented),
            _ => Err(GeectlError::new(
                ErrorKind::ServerError,
                format!("unknown Gitea review state: {state:?}"),
            )),
        }
    }
}

impl From<ReviewState> for OpinionState {
    fn from(state: ReviewState) -> Self {
        match state {
            ReviewState::New => OpinionState::Asked,
            ReviewState::Accepted => OpinionState::Approved,
            ReviewState::Declined => OpinionState::ChangesRequested,
            ReviewState::Superseded => OpinionState::Superseded,
            ReviewState::Obsoleted => OpinionState::Obsolete,
        }
    }
}

/// One endpoint of a pull request: the repository it comes from or goes
/// to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestEndpoint {
    /// `project/package` on OBS, `owner/repo` on Gitea.
    #[serde(default)]
    pub repository: String,
    /// The branch, on Gitea; `None` on OBS.
    #[serde(default)]
    pub branch: Option<String>,
    /// The head/base SHA on Gitea; the OBS source revision when the
    /// action carries one.
    #[serde(default)]
    pub commit: Option<String>,
}

/// One review on a pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewOpinion {
    /// The asked-of target on OBS (user, group, project, or package);
    /// the reviewer login on Gitea, or @<team name> for a team review.
    #[serde(default)]
    pub reviewer: String,
    /// The Gitea team's numeric id, when the review is asked of or
    /// given by a team: the address of the membership read that
    /// proves the acting identity holds the ask. `None` for a user
    /// review, and always `None` on OBS, which names groups, not
    /// numeric teams.
    #[serde(default)]
    pub team_id: Option<i64>,
    /// The OBS group the review is asked of, when it names one:
    /// the identity the group-membership read resolves. `None`
    /// for a user, project, or package review, and always `None`
    /// on Gitea, which names teams by id, not groups.
    #[serde(default)]
    pub group: Option<String>,
    /// The review's state.
    pub state: OpinionState,
    /// The review's comment, when it carries one.
    #[serde(default)]
    pub comment: String,
    /// When the review was given, when the backend records it.
    #[serde(default)]
    pub when: Option<String>,
}

/// One comment on a pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewComment {
    /// The comment id.
    pub id: u64,
    /// The comment author.
    #[serde(default)]
    pub author: String,
    /// When the comment was created.
    #[serde(default)]
    pub created: String,
    /// The comment body.
    #[serde(default)]
    pub body: String,
    /// The parent comment, for OBS threading; `None` on Gitea — issue
    /// comments do not thread.
    #[serde(default)]
    pub parent_id: Option<u64>,
    /// The target the comment discusses, when it is a comment on a
    /// diff. `None` on a plain comment, and on Gitea — issue comments
    /// carry no diff position.
    #[serde(default)]
    pub diff_target: Option<String>,
    /// The file the diff comment is on.
    #[serde(default)]
    pub diff_file: Option<String>,
    /// The line the diff comment is on.
    #[serde(default)]
    pub diff_line: Option<u64>,
}

/// The staging build coordinates for a Gitea pull request: the OBS
/// staging project the staging bot builds the pull request in, and
/// the package it builds there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagingCoordinates {
    /// The OBS staging project
    /// (`home:autogits_obs_staging_bot:<org>:PR:<n>`).
    pub project: String,
    /// The package built in the staging project.
    pub package: String,
}

/// The judged build status of a Gitea pull request's staged
/// build: the staging coordinates with the verdict over the
/// staged package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrBuildStatus {
    /// The staging project and package.
    pub coordinates: StagingCoordinates,
    /// The judged verdict for the staged package.
    pub outcome: VerdictOutcome,
}

/// The staging-project state of a Gitea pull request: the
/// staging coordinates with the staging project's build-results
/// matrix for the staged package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrStaging {
    /// The staging project and package.
    pub coordinates: StagingCoordinates,
    /// The staging project's build-results matrix.
    pub results: BuildResults,
}

/// The outcome of a review request: the names actually asked,
/// and the names skipped because they already had a pending
/// review. On Gitea nothing is ever skipped: the POST records
/// the request for any reviewer, and geectl performs no pending
/// check there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewRequestOutcome {
    /// The names the run asked.
    pub requested: Vec<String>,
    /// The names the run skipped as already pending.
    pub skipped: Vec<String>,
}

/// The staging bot's login: only a comment by this bot names the
/// staging project — a comment by anyone else carrying the same
/// link must not redirect the read at an arbitrary project.
const STAGING_BOT_LOGIN: &str = "autogits_obs_staging_bot";

/// The badge-link prefix the staging bot posts: the comment body is
/// exactly `![Build results](https://br.opensuse.org/status/<project>/<package>)`,
/// so the link target names the staging project and the package.
const STAGING_BADGE_URL_PREFIX: &str = "https://br.opensuse.org/status/";

/// Parse the staging build coordinates out of one comment body: the
/// staging bot's build-results badge link. `None` when the body
/// carries no such link; an error when the link is there but names
/// no usable project/package — a changed bot format is an error,
/// never a guessed coordinate. The bot's prose outcome comment
/// (`Build successful, for more information go in ...`) is never
/// parsed: it is English prose, and the build state is read typed
/// from OBS.
fn parse_staging_badge_link(body: &str) -> Result<Option<StagingCoordinates>, GeectlError> {
    let Some(start) = body.find(STAGING_BADGE_URL_PREFIX) else {
        return Ok(None);
    };
    let rest = &body[start + STAGING_BADGE_URL_PREFIX.len()..];
    let end = rest
        .find(|c: char| c == ')' || c.is_whitespace())
        .unwrap_or(rest.len());
    let path = &rest[..end];
    let mut segments = path.split('/');
    let invalid = || {
        GeectlError::new(
            ErrorKind::ServerError,
            format!(
                "unexpected staging-bot badge link: {STAGING_BADGE_URL_PREFIX}{path} does not name a staging project and package"
            ),
        )
    };
    let (Some(project), Some(package), None) = (segments.next(), segments.next(), segments.next())
    else {
        return Err(invalid());
    };
    if project.is_empty()
        || package.is_empty()
        || !valid_obs_name(project)
        || !valid_obs_name(package)
    {
        return Err(invalid());
    }
    Ok(Some(StagingCoordinates {
        project: project.to_string(),
        package: package.to_string(),
    }))
}

/// One pull request, read the same way on both backends. Fields a
/// backend does not have are defaulted (empty/false/`None`), so the
/// JSON keys are the same on every read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequest {
    /// The handle.
    pub reference: PullRequestRef,
    /// The title.
    #[serde(default)]
    pub title: String,
    /// The description (OBS) / body (Gitea); empty when none.
    #[serde(default)]
    pub description: String,
    /// The creator (OBS) / author login (Gitea).
    #[serde(default)]
    pub author: String,
    /// The unified state.
    pub status: PullRequestStatus,
    /// The Gitea draft flag; false on OBS.
    #[serde(default)]
    pub draft: bool,
    /// The Gitea merged flag; OBS accepted reads as merged.
    #[serde(default)]
    pub merged: bool,
    /// The Gitea mergeable flag; `None` on OBS.
    #[serde(default)]
    pub mergeable: Option<bool>,
    /// The Gitea merge-base SHA: the common ancestor of the head
    /// and base commits; `None` on OBS, whose requests carry no
    /// merge base.
    #[serde(default)]
    pub merge_base: Option<String>,
    /// Where the change comes from.
    #[serde(default)]
    pub source: PullRequestEndpoint,
    /// Where the change goes to.
    #[serde(default)]
    pub target: PullRequestEndpoint,
    /// How many actions the request carries: 1 on Gitea, the OBS
    /// action count on OBS. `source`/`target` are the first
    /// action's endpoints — a count above 1 says the request
    /// carries more than the endpoints shown.
    #[serde(default)]
    pub action_count: usize,
    /// One entry per review asked or given, in order.
    #[serde(default)]
    pub reviews: Vec<ReviewOpinion>,
    /// Gitea label names; empty on OBS.
    #[serde(default)]
    pub labels: Vec<String>,
}

impl PullRequest {
    /// Read an OBS submit request as the unified shape. The title
    /// is empty when the request carries none; the endpoints are
    /// the first action's — a request with several actions reads
    /// its first, and `action_count` names how many actions it
    /// carries. A review reads its asked-of target as the
    /// reviewer.
    pub fn from_obs(request: &Request) -> Result<Self, GeectlError> {
        let (source, target) = request
            .actions
            .first()
            .map(endpoints_for_action)
            .unwrap_or_default();
        let mut reviews = Vec::new();
        for review in &request.reviews {
            let target = ReviewTarget::new(
                review.by_user.as_deref(),
                review.by_group.as_deref(),
                review.by_project.as_deref(),
                review.by_package.as_deref(),
            )?;
            reviews.push(ReviewOpinion {
                reviewer: target.describe(),
                team_id: None,
                group: review.by_group.clone(),
                state: OpinionState::from(review.state),
                comment: review.comment.clone(),
                when: review.when.clone(),
            });
        }
        Ok(PullRequest {
            reference: PullRequestRef::Obs(request.id),
            title: request.title.clone().unwrap_or_default(),
            description: request.description.clone(),
            author: request.creator.clone(),
            status: PullRequestStatus::from(request.state.name),
            draft: false,
            merged: request.state.name == RequestState::Accepted,
            mergeable: None,
            merge_base: None,
            source,
            target,
            action_count: request.actions.len(),
            reviews,
            labels: Vec::new(),
        })
    }

    /// Read a Gitea pull request as the unified shape. The repo
    /// the PR was read from is the caller's `owner`/`repo`: the
    /// head repo is the fork, the base repo the target, and neither
    /// names the repo the PR belongs to.
    pub fn from_gitea(
        owner: &str,
        repo: &str,
        pr: &GiteaPullRequest,
        reviews: &[GiteaReview],
    ) -> Result<Self, GeectlError> {
        let mut opinions = Vec::new();
        for review in reviews {
            opinions.push(opinion_from_gitea_review(review)?);
        }
        Ok(PullRequest {
            reference: PullRequestRef::Gitea {
                owner: owner.to_string(),
                repo: repo.to_string(),
                number: pr.number,
            },
            // Terminal control characters are stripped from the
            // title, body, and label names: they are author text
            // from the server, and the unified PR reaches the
            // terminal through the show render.
            title: strip_terminal_controls(&pr.title),
            description: strip_terminal_controls(pr.body.as_deref().unwrap_or_default()),
            author: pr.user.login.clone(),
            status: PullRequestStatus::from_gitea(&pr.state, pr.merged)?,
            draft: pr.draft,
            merged: pr.merged,
            mergeable: pr.mergeable,
            merge_base: pr.merge_base.clone().filter(|s| !s.is_empty()),
            source: gitea_endpoint(&pr.head),
            target: gitea_endpoint(&pr.base),
            action_count: 1,
            reviews: opinions,
            labels: pr
                .labels
                .iter()
                .map(|label| strip_terminal_controls(&label.name))
                .collect(),
        })
    }
}

/// One endpoint of an OBS request, from a project and an optional
/// package: `project` alone when no package is named.
fn obs_endpoint(project: &str, package: Option<&str>) -> PullRequestEndpoint {
    PullRequestEndpoint {
        repository: match package {
            Some(package) => format!("{project}/{package}"),
            None => project.to_string(),
        },
        branch: None,
        commit: None,
    }
}

/// The source endpoint of an OBS submit-style action: the project
/// and package it comes from, with the source revision when the
/// action pins one.
fn obs_source_endpoint(project: &str, package: &str, rev: Option<&str>) -> PullRequestEndpoint {
    PullRequestEndpoint {
        repository: format!("{project}/{package}"),
        branch: None,
        commit: rev.map(str::to_string),
    }
}

/// The source and target endpoints of an OBS request action: the
/// submit-style actions read source and target, the target-only
/// actions (delete, role, bugowner) read an empty source and the
/// named target.
fn endpoints_for_action(action: &RequestAction) -> (PullRequestEndpoint, PullRequestEndpoint) {
    match action {
        RequestAction::Submit {
            source_project,
            source_package,
            source_rev,
            target_project,
            target_package,
            ..
        } => (
            obs_source_endpoint(source_project, source_package, source_rev.as_deref()),
            target_project
                .as_deref()
                .map_or_else(PullRequestEndpoint::default, |project| {
                    obs_endpoint(project, target_package.as_deref())
                }),
        ),
        RequestAction::Delete {
            target_project,
            target_package,
            ..
        }
        | RequestAction::AddRole {
            target_project,
            target_package,
            ..
        }
        | RequestAction::SetBugowner {
            target_project,
            target_package,
            ..
        } => (
            PullRequestEndpoint::default(),
            obs_endpoint(target_project, target_package.as_deref()),
        ),
        RequestAction::ChangeDevel {
            source_project,
            source_package,
            target_project,
            target_package,
        } => (
            obs_source_endpoint(source_project, source_package, None),
            obs_endpoint(target_project, Some(target_package)),
        ),
        RequestAction::MaintenanceIncident {
            source_project,
            source_package,
            target_project,
            target_package,
            ..
        }
        | RequestAction::MaintenanceRelease {
            source_project,
            source_package,
            target_project,
            target_package,
            ..
        }
        | RequestAction::Release {
            source_project,
            source_package,
            target_project,
            target_package,
            ..
        } => (
            obs_endpoint(source_project, source_package.as_deref()),
            obs_endpoint(target_project, target_package.as_deref()),
        ),
    }
}

/// One endpoint of a Gitea pull request: the repo the branch lives
/// in (empty when the fork is deleted), the branch, and the head
/// commit SHA.
fn gitea_endpoint(endpoint: &GiteaPullRequestRef) -> PullRequestEndpoint {
    PullRequestEndpoint {
        repository: endpoint
            .repo
            .as_ref()
            .map(|repo| repo.full_name.clone())
            .unwrap_or_default(),
        branch: Some(endpoint.branch.clone()),
        commit: Some(endpoint.sha.clone()),
    }
}

/// The list shape for pull-request triage: detail is a `show` call
/// away.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestSummary {
    /// The handle.
    pub reference: PullRequestRef,
    /// The title.
    #[serde(default)]
    pub title: String,
    /// The creator (OBS) / author login (Gitea).
    #[serde(default)]
    pub author: String,
    /// The unified state.
    pub status: PullRequestStatus,
    /// Where the change comes from.
    #[serde(default)]
    pub source: PullRequestEndpoint,
    /// Where the change goes to.
    #[serde(default)]
    pub target: PullRequestEndpoint,
    /// How many actions the request carries: 1 on Gitea, the OBS
    /// action count on OBS. See `PullRequest::action_count`.
    #[serde(default)]
    pub action_count: usize,
}

impl PullRequestSummary {
    /// Read an OBS submit request as the list shape.
    pub fn from_obs(request: &Request) -> Result<Self, GeectlError> {
        let pull_request = PullRequest::from_obs(request)?;
        Ok(PullRequestSummary {
            reference: pull_request.reference,
            title: pull_request.title,
            author: pull_request.author,
            status: pull_request.status,
            source: pull_request.source,
            target: pull_request.target,
            action_count: pull_request.action_count,
        })
    }

    /// Read a Gitea pull request as the list shape.
    pub fn from_gitea(owner: &str, repo: &str, pr: &GiteaPullRequest) -> Result<Self, GeectlError> {
        let pull_request = PullRequest::from_gitea(owner, repo, pr, &[])?;
        Ok(PullRequestSummary {
            reference: pull_request.reference,
            title: pull_request.title,
            author: pull_request.author,
            status: pull_request.status,
            source: pull_request.source,
            target: pull_request.target,
            action_count: pull_request.action_count,
        })
    }

    /// Read a global-search item as the list shape. The search
    /// answer carries no head/base endpoints, so both read empty;
    /// the repo comes from the item's `repository` block. The
    /// search reads a surviving item back for its endpoints, so
    /// this shape is the filter input, never the returned summary.
    pub fn from_gitea_issue(issue: &GiteaIssue) -> Result<Self, GeectlError> {
        let (owner, repo) = issue.repository.full_name.split_once('/').ok_or_else(|| {
            GeectlError::new(
                ErrorKind::ServerError,
                format!(
                    "unexpected Gitea issue-search response: repository {:?} is not owner/repo",
                    issue.repository.full_name
                ),
            )
        })?;
        let merged = issue.pull_request.as_ref().is_some_and(|pr| pr.merged);
        Ok(PullRequestSummary {
            reference: PullRequestRef::Gitea {
                owner: owner.to_string(),
                repo: repo.to_string(),
                number: issue.number,
            },
            title: issue.title.clone(),
            author: issue.user.login.clone(),
            status: PullRequestStatus::from_gitea(&issue.state, merged)?,
            source: PullRequestEndpoint::default(),
            target: PullRequestEndpoint::default(),
            action_count: 1,
        })
    }
}

/// A pull-request search: the filters `pull-request search`
/// carries. The backend scopes the search to one arm; with no
/// backend both arms run, OBS first then Gitea. The states are
/// the unified states; with none given each arm applies its own
/// default (new/review/declined on OBS, open on Gitea). The
/// creator filters by author. The reviewer filters by review
/// requested of that login: on Gitea only the token owner's
/// login (the server filters review requests for the
/// authenticated user only), on OBS an open review addressed to
/// the login. The search answer carries no requested-reviewer
/// info, so the filter is server-side only.
/// The repo scopes the Gitea arm to one repo
/// (`owner`/`repo`); a repo-scoped search needs the Gitea
/// backend — the OBS arm has no repo to scope to.
#[derive(Debug, Clone, Default)]
pub struct PullRequestSearch {
    /// Only this backend, or both when unset.
    pub backend: Option<PullRequestBackend>,
    /// Only these unified states, or each arm's default when empty.
    pub states: Vec<PullRequestStatus>,
    /// Only pull requests by this author, when set.
    pub creator: Option<String>,
    /// Only pull requests with review requested of this login,
    /// when set. On Gitea only the token owner's login (the
    /// server filters review requests for the authenticated user
    /// only); on OBS an open review addressed to the login.
    pub reviewer: Option<String>,
    /// Only this Gitea repo, when set; needs the Gitea backend.
    pub repo: Option<(String, String)>,
}

impl PullRequestSearch {
    /// Check the filters before any arm runs: a repo-scoped search
    /// needs the Gitea backend — the OBS arm has no repo to scope
    /// to, so without it the repo filter would be silently ignored.
    /// The state filter is not checked here: which states are
    /// producible depends on the arms that actually run, so it is
    /// checked by [`validate_states`](Self::validate_states)
    /// against the runnable arms, inside `search`.
    pub fn validate(&self) -> Result<(), GeectlError> {
        if self.repo.is_some() && self.backend != Some(PullRequestBackend::Gitea) {
            return Err(GeectlError::new(
                ErrorKind::UnsupportedFlagForBackend,
                "a repo-scoped search needs backend gitea: the OBS arm has no repo to scope to",
            ));
        }
        Ok(())
    }

    /// Check the state filter against the arms that run: a state
    /// only reads as the states it names when every arm in `arms`
    /// can produce it — a state an in-scope arm cannot produce
    /// would return arm-skewed results instead of the filter. OBS
    /// has no closed state (its declined requests read as
    /// declined), and no Gitea pull request can ever be declined,
    /// withdrawn, superseded, or deleted. Reject the filter and
    /// name the backend to scope to, instead of running it.
    pub fn validate_states(&self, arms: &[PullRequestBackend]) -> Result<(), GeectlError> {
        if self.states.contains(&PullRequestStatus::Closed)
            && arms.contains(&PullRequestBackend::Obs)
        {
            return Err(GeectlError::new(
                ErrorKind::InvalidInput,
                "--state closed is never produced by OBS: OBS has no closed state; its declined requests read as declined — scope the search with --backend gitea",
            ));
        }
        for state in [
            PullRequestStatus::Declined,
            PullRequestStatus::Withdrawn,
            PullRequestStatus::Superseded,
            PullRequestStatus::Deleted,
        ] {
            if self.states.contains(&state) && arms.contains(&PullRequestBackend::Gitea) {
                return Err(GeectlError::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "--state {} is never produced by Gitea: no Gitea pull request can ever be {} — scope the search with --backend obs",
                        state.as_str(),
                        state.as_str(),
                    ),
                ));
            }
        }
        Ok(())
    }
}

/// The result of a pull-request search: the summaries, plus which
/// arms ran and which were skipped for missing credentials — a
/// partial result names the arm it did not read, so no caller
/// re-derives the skip from the credential state. The global Gitea
/// search also names the items it skipped when their read-back
/// failed as not-found, so a deleted pull request never fails the
/// search silently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestSearchResult {
    /// The pull requests found, OBS first then Gitea.
    pub summaries: Vec<PullRequestSummary>,
    /// The arms the search ran on.
    pub searched: Vec<PullRequestBackend>,
    /// The in-scope arms skipped for missing credentials.
    pub skipped: Vec<PullRequestBackend>,
    /// The global-search items skipped on a failed read-back, in
    /// search order, each with the error that skipped it.
    pub skipped_items: Vec<SkippedSearchItem>,
}

/// One global-search item skipped on a failed read-back: the
/// reference the search answer carried, and the error that
/// skipped it. The kind stays structured — the error is never
/// reduced to a bare string — so a caller can tell a deleted
/// pull request from a failure that should have aborted the
/// search.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedSearchItem {
    /// The skipped pull request.
    pub reference: PullRequestRef,
    /// The kind of the error that skipped it.
    pub kind: ErrorKind,
    /// Why the read-back failed.
    pub error: String,
}

/// What to file: a submit request or a Gitea pull request. The
/// OBS arm carries the whole payload; the Gitea arm carries the
/// repo with the create options — the options alone name no repo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitTarget {
    /// File an OBS submit request from this payload.
    Obs(SrPayload),
    /// Create a Gitea pull request in this repo with these options.
    Gitea {
        /// The repo owner.
        owner: String,
        /// The repo name.
        repo: String,
        /// The pull request to create.
        options: PrCreateOptions,
    },
}

/// What to file as a maintenance update: an OBS maintenance
/// incident or a Gitea pull request against a maintained branch.
/// The OBS arm carries the whole incident payload; the Gitea arm
/// carries the repo with the create options — the options alone
/// name no repo. The caller names the forge explicitly by
/// constructing the target: there is no silent fallback across
/// forges, and a target for a forge whose arm is not configured
/// fails closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MaintenanceTarget {
    /// File an OBS maintenance incident from this payload.
    Obs(MaintenanceIncidentPayload),
    /// Create a Gitea pull request in this repo with these options.
    Gitea {
        /// The repo owner.
        owner: String,
        /// The repo name.
        repo: String,
        /// The pull request to create.
        options: PrCreateOptions,
    },
}

/// A filed submission: the handle, plus the handles it superseded.
/// The OBS arm files through [`SrFiling::file`] (a submit request)
/// or [`SrFiling::file_maintenance_incident`] (a maintenance
/// incident), so it supersedes only the open requests for the filed
/// payload's identity from the authenticated user when it files,
/// and the caller learns which requests died; the named-plus-
/// package-wide scope belongs to [`SrFiling::refile`], which
/// returns a `FiledRequest`, not a `Submitted`. The Gitea arm
/// creates without superseding, so its list is empty. In dry-run
/// there is no submission at all (`submit` returns `None`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submitted {
    /// The filed submission, by its backend-neutral handle.
    pub reference: PullRequestRef,
    /// The handles superseded with it, in supersede order.
    pub superseded: Vec<PullRequestRef>,
    /// The submit-time provenance of a filed Gitea pull request:
    /// the source and base it was filed from, and the instance it
    /// was filed on. `None` on an OBS filing — the OBS cleanup
    /// verifies against the live request's submit actions instead —
    /// and when the create answer names no repos.
    pub provenance: Option<SubmittedProvenance>,
    /// The source-freshness check outcome for a live OBS filing:
    /// `Some` when the OBS arm filed, `None` for the Gitea arm,
    /// which has no OBS freshness concept.
    pub freshness: Option<FreshnessOutcome>,
}

/// The submit-time provenance of a filed Gitea pull request: the
/// coordinates `pull-request cleanup` verifies the recorded pull
/// request against before wiping the checkout's build roots. The
/// source and base come from the create answer, so a checkout
/// re-pointed after filing cannot launder another pull request
/// into the record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmittedProvenance {
    /// The fork repo the pull request was filed from (`owner/repo`).
    pub source_repo: String,
    /// The branch the pull request was filed from.
    pub source_branch: String,
    /// The repo the pull request targets (`owner/repo`).
    pub base_repo: String,
    /// The branch the pull request targets.
    pub base_branch: String,
    /// The Gitea instance base URL the pull request was filed on.
    pub instance: String,
}

/// What to file, in backend-neutral form: every field a filing
/// can carry, each arm taking what it needs and refusing the
/// other's. The OBS arm needs the target project, the
/// description, and the changes entry; the Gitea arm needs the
/// title. The checkout supplies the rest — the source for OBS,
/// the origin and branches for Gitea.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubmitFiling {
    /// The project the request targets. OBS only.
    pub target_project: Option<String>,
    /// The package in the target project. OBS only; the checkout
    /// package when unset.
    pub target_package: Option<String>,
    /// The request description. OBS only.
    pub description: Option<String>,
    /// The one `.changes` entry for this submission. OBS only.
    pub changes_entry: Option<String>,
    /// A CVE this submission claims to fix. OBS only.
    pub cve: Vec<String>,
    /// Keep the source branch on accept instead of deleting it.
    /// OBS only.
    pub without_cleanup: bool,
    /// Allow these new hard dependencies to be missing from Factory
    /// when filing: repeatable, one dep name per flag
    /// (`--allow-missing-factory-dep` on the CLI). OBS only; a new
    /// hard dep with no same-named Factory package is otherwise
    /// refused at file time.
    pub allow_missing_factory_deps: Vec<String>,
    /// The repo to open the pull request in (`owner/repo`).
    /// Gitea only.
    pub repo: Option<String>,
    /// The branch the change comes from. Gitea only.
    pub head: Option<String>,
    /// The branch the pull request targets. Gitea only.
    pub base: Option<String>,
    /// The pull request title. Gitea only.
    pub title: Option<String>,
    /// The pull request body. Gitea only.
    pub body: Option<String>,
    /// Open the pull request as a draft. Gitea only.
    pub draft: bool,
}

/// What `submit_from_checkout` filed — or would file in
/// dry-run: the submission (`None` in dry-run) and the target
/// it resolved from the checkout, for the caller to render the
/// plan from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmitOutcome {
    /// The filed submission, `None` in dry-run.
    pub submitted: Option<Submitted>,
    /// The target the checkout resolved to.
    pub target: SubmitTarget,
}

/// The uniform pull-request client: one interface over the OBS and
/// Gitea clients. An arm is `None` when its credentials are not
/// configured: a read on that arm fails closed naming the missing
/// credentials, and a read on the other arm never needs them.
pub struct PullRequestClient<'a> {
    obs: Option<&'a ObsClient<'a>>,
    gitea: Option<&'a GiteaClient<'a>>,
    scm_head_resolver: Option<&'a ScmHeadResolver<'a>>,
    debug: Debug,
}

impl<'a> PullRequestClient<'a> {
    /// Build the uniform client from the two backend clients.
    /// Either arm may be `None` when its credentials are not
    /// configured; a read on the missing arm fails closed, a read
    /// on the other arm never needs it.
    pub fn new(obs: Option<&'a ObsClient<'a>>, gitea: Option<&'a GiteaClient<'a>>) -> Self {
        PullRequestClient {
            obs,
            gitea,
            scm_head_resolver: None,
            debug: Debug::disabled(),
        }
    }

    /// Report the channel's decision lines (the filing supersede
    /// decisions) to `debug` instead of dropping them. The sink is
    /// off by default; the caller that owns the debug channel
    /// passes its sink here, like the backend clients' own
    /// `with_debug`.
    pub fn with_debug(mut self, debug: Debug) -> Self {
        self.debug = debug;
        self
    }

    /// Wire the resolver the OBS-arm filing path reads the expected
    /// head through — lazily, only after the source is found
    /// git-backed (meta `<scmsync>` or `_scmsync.obsinfo`
    /// fallback). See [`SrFiling::with_scm_head_resolver`].
    pub fn with_scm_head_resolver(mut self, resolver: Option<&'a ScmHeadResolver<'a>>) -> Self {
        self.scm_head_resolver = resolver;
        self
    }

    /// The OBS backend client, when configured.
    pub fn obs(&self) -> Option<&ObsClient<'a>> {
        self.obs
    }

    /// The Gitea backend client, when configured.
    pub fn gitea(&self) -> Option<&GiteaClient<'a>> {
        self.gitea
    }

    /// The Gitea instance base URL, when the client carries a
    /// Gitea arm: the instance a recorded pull request's
    /// provenance is checked against, so a record filed on
    /// another instance never authorizes a wipe here.
    pub fn gitea_base_url(&self) -> Option<&str> {
        self.gitea.map(|gitea| gitea.base_url())
    }

    /// Read one pull request as the unified shape: the OBS arm
    /// reads the request with its reviews, the Gitea arm reads the
    /// PR and its reviews. A Gitea reviews fetch that fails fails
    /// the read: a returned PR always carries its reviews, so
    /// `reviews: []` means "no reviews" on both arms.
    pub fn show(&self, reference: &PullRequestRef) -> Result<PullRequest, GeectlError> {
        match reference {
            PullRequestRef::Obs(id) => {
                let obs = self.obs.ok_or_else(missing_obs_arm)?;
                let request = obs.show_request(&id.to_string())?;
                PullRequest::from_obs(&request)
            }
            PullRequestRef::Gitea {
                owner,
                repo,
                number,
            } => {
                let gitea = self.gitea.ok_or_else(missing_gitea_arm)?;
                let pr = gitea.pr_get(owner, repo, *number)?;
                let reviews = gitea.pr_reviews(owner, repo, *number)?;
                PullRequest::from_gitea(owner, repo, &pr, &reviews)
            }
        }
    }

    /// Read the diff of a pull request: the unified diff on both
    /// arms — `request diff` on OBS, the Gitea `.diff` on a Gitea
    /// pull request. With `xml` the OBS arm renders the request
    /// XML with the diff injected, like `request diff --xml`;
    /// `--xml` on a Gitea ref is refused, since a Gitea pull
    /// request has no request XML. The diff is returned as the raw
    /// response body, unparsed: it is caller-consumed text, not a
    /// structure the library acts on.
    pub fn diff(&self, reference: &PullRequestRef, xml: bool) -> Result<String, GeectlError> {
        match reference {
            PullRequestRef::Obs(id) => {
                let obs = self.obs.ok_or_else(missing_obs_arm)?;
                obs.request_diff(&id.to_string(), xml)
            }
            PullRequestRef::Gitea {
                owner,
                repo,
                number,
            } => {
                if xml {
                    return Err(GeectlError::new(
                        ErrorKind::UnsupportedFlagForBackend,
                        "--xml does not apply to a Gitea pull request: a Gitea pull request has no request XML",
                    ));
                }
                let gitea = self.gitea.ok_or_else(missing_gitea_arm)?;
                gitea.pr_diff(owner, repo, *number)
            }
        }
    }

    /// The read-back cap on the global Gitea search: past this
    /// many read-backs the search fails naming the search to
    /// narrow instead of reading every surviving item back one
    /// by one. The verified searches read back a handful of
    /// items, so 1000 leaves wide headroom while bounding the
    /// worst case to 1000 sequential reads.
    const GITEA_SEARCH_READ_BACK_CAP: usize = 1000;

    /// Search pull requests as the list shape. With no backend
    /// both arms run, OBS first then Gitea; a backend scopes the
    /// search to that arm. An arm without credentials is skipped:
    /// the search runs on the configured arm(s), and only a
    /// search with no arm at all fails closed naming the missing
    /// credentials. The state filter is validated against the arms
    /// that run, so an unscoped `--state closed` runs on Gitea
    /// alone when OBS has no credentials, instead of failing
    /// before arm selection — and still refuses when OBS is
    /// runnable, since OBS cannot produce closed. Both arms filter
    /// server-side (the state mapping, the creator, and the
    /// reviewer: `review_requested` on Gitea, token owner only;
    /// an open review addressed to the login on OBS). A
    /// reviewer-scoped search runs the global search even with
    /// a repo given, since the repo-scoped list has no reviewer
    /// filter. An unscoped reviewer naming anyone but the
    /// token owner fails fast, naming the OBS-only spelling,
    /// before either arm runs, when a Gitea client is present.
    /// The Gitea arm filters client-side to the exact
    /// states, creator, and repo as a backstop, since the
    /// repo-scoped list has no author filter, the search
    /// endpoint has no repo scope, and the wire states do not
    /// map one-to-one to the unified states. The global
    /// search reads each surviving pull request back for its
    /// endpoints, since the search answer carries no head/base.
    /// A read-back that fails as not-found skips that item and
    /// reports it in the answer's `skipped_items`; any other
    /// read-back failure aborts the search. Read-backs are
    /// bounded: past [`Self::GITEA_SEARCH_READ_BACK_CAP`] the
    /// search fails naming the search to narrow, and the
    /// search-endpoint read is bounded the same way — past 100
    /// full pages it fails as `SearchTooBroad` instead of reading
    /// unboundedly; a search of exactly 100 full pages is
    /// returned, since the read fetches one more page to prove
    /// it is longer. A repo-scoped
    /// search needs the Gitea backend; without it the search
    /// fails as invalid input instead of returning unscoped OBS
    /// hits. The result names the arms searched and skipped, so
    /// a partial result is never silent about the arm it did
    /// not read.
    pub fn search(
        &self,
        query: &PullRequestSearch,
    ) -> Result<PullRequestSearchResult, GeectlError> {
        query.validate()?;
        let in_scope: Vec<PullRequestBackend> = match query.backend {
            Some(backend) => vec![backend],
            None => vec![PullRequestBackend::Obs, PullRequestBackend::Gitea],
        };
        let runnable: Vec<PullRequestBackend> = in_scope
            .iter()
            .copied()
            .filter(|backend| match backend {
                PullRequestBackend::Obs => self.obs.is_some(),
                PullRequestBackend::Gitea => self.gitea.is_some(),
            })
            .collect();
        // Validate against the runnable arms when any run, else
        // the in-scope arms: a search with no credentials still
        // refuses an unproducible state as invalid input, before
        // the missing-arm failure.
        let validation_arms = if runnable.is_empty() {
            &in_scope
        } else {
            &runnable
        };
        query.validate_states(validation_arms)?;
        // An unscoped reviewer search runs the OBS arm first, so a
        // reviewer naming anyone but the token owner would fail in
        // the Gitea arm after the OBS hits were already collected,
        // and the error would discard them — when a Gitea client is
        // present (without one the owner is unknowable, so the search
        // proceeds to the missing-arm error). Fail fast instead,
        // naming the OBS-only spelling, before either arm runs.
        if query.backend.is_none() {
            if let Some(reviewer) = &query.reviewer {
                if let Some(gitea) = self.gitea {
                    let owner = gitea.current_user_login()?;
                    if !owner.eq_ignore_ascii_case(reviewer) {
                        return Err(GeectlError::new(
                            ErrorKind::InvalidInput,
                            format!(
                                "reviewer {reviewer:?} is not the token owner ({owner}): the Gitea arm filters review requests for the authenticated user only; pass --backend obs to search OBS only"
                            ),
                        ));
                    }
                }
            }
        }
        let mut summaries = Vec::new();
        let mut searched = Vec::new();
        let mut skipped_items = Vec::new();
        let skipped: Vec<PullRequestBackend> = in_scope
            .iter()
            .copied()
            .filter(|backend| !runnable.contains(backend))
            .collect();
        if query.backend.is_none() || query.backend == Some(PullRequestBackend::Obs) {
            if let Some(obs) = self.obs {
                searched.push(PullRequestBackend::Obs);
                let mut search = RequestSearch::new();
                if let Some(states) = obs_states_for(&query.states) {
                    search = search.states(states);
                }
                if let Some(creator) = &query.creator {
                    search = search.creators(vec![creator.clone()]);
                }
                if let Some(reviewer) = &query.reviewer {
                    search = search.reviewers(vec![reviewer.clone()]);
                }
                for request in &obs.search_requests(&search)? {
                    summaries.push(PullRequestSummary::from_obs(request)?);
                }
            }
        }
        if query.backend.is_none() || query.backend == Some(PullRequestBackend::Gitea) {
            if let Some(gitea) = self.gitea {
                searched.push(PullRequestBackend::Gitea);
                let wire = gitea_state_for(&query.states);
                // The repo-scoped list has no reviewer filter, so a
                // reviewer-scoped search runs the global search even
                // with a repo given; the retain below scopes it.
                let mut items = match (&query.repo, &query.reviewer) {
                    (Some((owner, repo)), None) => gitea
                        .pr_list(owner, repo, wire)?
                        .iter()
                        .map(|pr| PullRequestSummary::from_gitea(owner, repo, pr))
                        .collect::<Result<Vec<_>, _>>()?,
                    _ => {
                        let mut items = Vec::new();
                        let mut read_backs = 0usize;
                        for issue in &gitea.pr_search_scoped(
                            wire,
                            query.creator.as_deref(),
                            query.reviewer.as_deref(),
                        )? {
                            let summary = PullRequestSummary::from_gitea_issue(issue)?;
                            if !matches_query(&summary, query) {
                                continue;
                            }
                            // The search answer carries no head/base
                            // endpoints, so the pull request is read
                            // back to populate its source and target,
                            // like the repo-scoped list answers them.
                            // The filter above runs first, so a dropped
                            // item costs no read.
                            let PullRequestRef::Gitea {
                                owner,
                                repo,
                                number,
                            } = summary.reference
                            else {
                                unreachable!("a Gitea issue-search item always builds a Gitea ref");
                            };
                            if read_backs >= Self::GITEA_SEARCH_READ_BACK_CAP {
                                return Err(GeectlError::new(
                                    ErrorKind::SearchTooBroad,
                                    format!(
                                        "the global Gitea search read back more than {} pull requests; narrow the search (a creator, a reviewer, a repo, or a state) and retry",
                                        Self::GITEA_SEARCH_READ_BACK_CAP
                                    ),
                                ));
                            }
                            read_backs += 1;
                            let pr = match gitea.pr_get(&owner, &repo, number) {
                                Ok(pr) => pr,
                                Err(err) if err.kind() == ErrorKind::NotFound => {
                                    skipped_items.push(SkippedSearchItem {
                                        reference: PullRequestRef::Gitea {
                                            owner,
                                            repo,
                                            number,
                                        },
                                        kind: err.kind(),
                                        error: err.to_string(),
                                    });
                                    continue;
                                }
                                Err(err) => return Err(err),
                            };
                            items.push(PullRequestSummary::from_gitea(&owner, &repo, &pr)?);
                        }
                        items
                    }
                };
                items.retain(|summary| matches_query(summary, query));
                summaries.extend(items);
            }
        }
        if searched.is_empty() {
            // No arm ran: the search had nothing to read from.
            // The first arm in scope names the missing
            // credentials, as a scoped search without its arm
            // does.
            return Err(match query.backend {
                Some(PullRequestBackend::Gitea) => missing_gitea_arm(),
                _ => missing_obs_arm(),
            });
        }
        Ok(PullRequestSearchResult {
            summaries,
            searched,
            skipped,
            skipped_items,
        })
    }

    /// Whether a `--commit` pin is supported for this handle: the
    /// recorded limitation a queue can ask about before approving
    /// with one, instead of hitting the runtime refusal. Gitea
    /// only: a Gitea review is recorded against the head commit
    /// server-side. OBS reviews carry no revision, so a pin on an
    /// OBS ref is refused.
    pub fn commit_pin_supported(reference: &PullRequestRef) -> bool {
        matches!(reference, PullRequestRef::Gitea { .. })
    }

    /// Approve a pull request as the review asked of `target`:
    /// `Some` target acts on that target, `None` acts on the
    /// review asked of the acting user. A `Some` target on a
    /// Gitea ref is refused: a Gitea review is always acted on as
    /// the token owner. With `commit` the approval is pinned to
    /// that head commit (Gitea only): the review is recorded
    /// against it server-side, and is refused when the head has
    /// moved. The pin is best-effort: the head is read just before
    /// the review posts, so a push landing between the read and
    /// the post is not caught; on an OBS ref a commit is refused.
    /// Whether a pin is supported for a handle is
    /// [`commit_pin_supported`](Self::commit_pin_supported).
    /// Returns the recorded opinion, or `None` in dry-run.
    pub fn approve(
        &self,
        reference: &PullRequestRef,
        target: Option<&ReviewTarget>,
        message: Option<&str>,
        commit: Option<&str>,
        dry_run: &DryRun,
    ) -> Result<Option<ReviewOpinion>, GeectlError> {
        self.set_review_state(
            reference,
            target,
            ReviewState::Accepted,
            message,
            commit,
            dry_run,
        )
    }

    /// Ask for changes on a pull request, as `approve` but with
    /// the review declined instead of accepted. The `commit` pin
    /// behaves as in `approve`: the review is recorded against
    /// that head commit on a Gitea ref, and is refused when the
    /// head has moved. The pin is best-effort, as in `approve`:
    /// a push landing between the head read and the review post
    /// is not caught.
    pub fn request_changes(
        &self,
        reference: &PullRequestRef,
        target: Option<&ReviewTarget>,
        message: Option<&str>,
        commit: Option<&str>,
        dry_run: &DryRun,
    ) -> Result<Option<ReviewOpinion>, GeectlError> {
        self.set_review_state(
            reference,
            target,
            ReviewState::Declined,
            message,
            commit,
            dry_run,
        )
    }

    /// Comment on a pull request. `parent` threads the reply
    /// under that comment on OBS and is refused on a Gitea ref:
    /// issue comments do not thread. Returns the created comment,
    /// or `None` in dry-run.
    pub fn comment(
        &self,
        reference: &PullRequestRef,
        body: &str,
        parent: Option<&str>,
        dry_run: &DryRun,
    ) -> Result<Option<ReviewComment>, GeectlError> {
        match reference {
            PullRequestRef::Obs(id) => {
                let obs = self.obs.ok_or_else(missing_obs_arm)?;
                // The body and parent validate before any read: an
                // empty body or a malformed parent fails without
                // the baseline read, and the parsed parent is what
                // the re-read matches on.
                let parent_id = validate_comment_body_and_parent(body, parent)?;
                if dry_run.enabled() {
                    obs.add_comment(&id.to_string(), body, parent, dry_run)?;
                    return Ok(None);
                }
                // The POST answers only a status, no id: the posted
                // comment is identified by re-reading the list. The
                // list is read once before the post, and the match
                // takes the newest comment with this text whose id
                // is above every id in that baseline — OBS assigns
                // comment ids in creation order, so the match is the
                // comment this post created, not an identical body
                // posted earlier. The baseline read fails closed
                // before the post: without it the re-read cannot
                // tell the new comment from an old duplicate.
                // add_comment required credentials; with a username
                // the acting user is known here, with an API token
                // the match is by body alone. The one case this
                // cannot tell apart is a same-body comment by the
                // same author landing between the two reads; that
                // window is the post itself.
                let baseline = obs.list_comments(&id.to_string()).map_err(|err| {
                    GeectlError::new(
                        err.kind(),
                        format!(
                            "read of the comments on submit request {id} before commenting failed: {err}"
                        ),
                    )
                })?;
                let baseline = baseline.iter().map(|comment| comment.id).max();
                obs.add_comment(&id.to_string(), body, parent, dry_run)?;
                let author = obs.credentials().username();
                let comments = obs.list_comments(&id.to_string()).map_err(|err| {
                    GeectlError::new(
                        err.kind(),
                        format!(
                            "re-read of the comments on submit request {id} after commenting failed: {err}"
                        ),
                    )
                })?;
                comments
                    .iter()
                    .rev()
                    .find(|comment| {
                        comment.body == body
                            && author.is_none_or(|author| comment.who == author)
                            && baseline.is_none_or(|baseline| comment.id > baseline)
                            && comment.parent_id == parent_id
                    })
                    .map(|comment| ReviewComment {
                        id: comment.id,
                        author: comment.who.clone(),
                        created: comment.when.clone(),
                        // Terminal control characters are stripped
                        // from the body: commenter text, rendered
                        // to the terminal.
                        body: strip_terminal_controls(&comment.body),
                        parent_id: comment.parent_id,
                        diff_target: comment.diff.as_ref().map(|diff| diff.target.clone()),
                        diff_file: comment.diff.as_ref().map(|diff| diff.file.clone()),
                        diff_line: comment.diff.as_ref().map(|diff| diff.line),
                    })
                    .ok_or_else(|| {
                        GeectlError::new(
                            ErrorKind::ServerError,
                            match author {
                                Some(author) => format!(
                                    "re-read of the comments on submit request {id} after commenting found no new comment by {author} with the posted text"
                                ),
                                None => format!(
                                    "re-read of the comments on submit request {id} after commenting found no new comment with the posted text"
                                ),
                            },
                        )
                    })
                    .map(Some)
            }
            PullRequestRef::Gitea {
                owner,
                repo,
                number,
            } => {
                if let Some(parent) = parent {
                    return Err(GeectlError::new(
                        ErrorKind::UnsupportedFlagForBackend,
                        format!(
                            "--parent {parent} does not apply to a Gitea pull request: issue comments do not thread"
                        ),
                    ));
                }
                let gitea = self.gitea.ok_or_else(missing_gitea_arm)?;
                // An empty body fails like the OBS arm, before the
                // post: a comment with no text says nothing.
                validate_comment_body_and_parent(body, None)?;
                let comment = gitea.pr_comment_add(owner, repo, *number, body, dry_run)?;
                Ok(comment.map(|comment| ReviewComment {
                    id: comment.id,
                    author: comment.user.map(|user| user.login).unwrap_or_default(),
                    created: comment.created_at.unwrap_or_default(),
                    // Terminal control characters are stripped from
                    // the body: commenter text, rendered to the
                    // terminal.
                    body: strip_terminal_controls(&comment.body),
                    parent_id: None,
                    diff_target: None,
                    diff_file: None,
                    diff_line: None,
                }))
            }
        }
    }

    /// Edit a pull request's title and body. The OBS arm has no
    /// equivalent operation, so an OBS ref is refused before any
    /// argument validation. On Gitea the PATCH answers the edited
    /// pull request, so the edited record is returned directly —
    /// but the reviews are read after the PATCH, like `show()`
    /// reads them, so the returned record never claims a
    /// review-less PR. At least one of title and body must be
    /// given; an empty title is refused (an empty body clears the
    /// pull request's body). Returns the edited pull request, or
    /// `None` in dry-run.
    pub fn edit(
        &self,
        reference: &PullRequestRef,
        title: Option<&str>,
        body: Option<&str>,
        dry_run: &DryRun,
    ) -> Result<Option<PullRequest>, GeectlError> {
        match reference {
            PullRequestRef::Obs(id) => Err(GeectlError::new(
                ErrorKind::UnsupportedFlagForBackend,
                format!(
                    "edit changes the title and body of a Gitea pull request; {id} is an OBS submit request"
                ),
            )),
            PullRequestRef::Gitea {
                owner,
                repo,
                number,
            } => {
                if title.is_none() && body.is_none() {
                    return Err(GeectlError::new(
                        ErrorKind::InvalidInput,
                        "edit needs --title or --body: nothing to change",
                    ));
                }
                if let Some(title) = title {
                    if title.is_empty() {
                        return Err(GeectlError::new(
                            ErrorKind::InvalidInput,
                            "edit needs a non-empty --title",
                        ));
                    }
                }
                let gitea = self.gitea.ok_or_else(missing_gitea_arm)?;
                let pr = gitea.pr_edit(owner, repo, *number, title, body, dry_run)?;
                match pr {
                    Some(pr) => {
                        let reviews = gitea.pr_reviews(owner, repo, *number)?;
                        let pull_request =
                            PullRequest::from_gitea(owner, repo, &pr, &reviews)?;
                        Ok(Some(pull_request))
                    }
                    None => Ok(None),
                }
            }
        }
    }

    /// Post the build-link comment on a pull request: one comment
    /// carrying the OBS package page for the test project and
    /// package, plus a one-line per-instance status summary from
    /// the read, so the comment is useful before the reviewer
    /// opens the link. The comment is posted once, on PR opening;
    /// there is no polling, no live update, and no edit. The link
    /// comes from [`crate::obs::package_show_url`], formed by the
    /// caller before the results read so a non-production host
    /// fails before any network. Refuses an OBS ref: the build
    /// link belongs on the Gitea pull request. Returns the created
    /// comment, or `None` in dry-run.
    pub fn build_comment(
        &self,
        reference: &PullRequestRef,
        project: &str,
        package: &str,
        link: &str,
        outcomes: &[InstanceBuildResults],
        dry_run: &DryRun,
    ) -> Result<Option<ReviewComment>, GeectlError> {
        match reference {
            PullRequestRef::Obs(id) => Err(GeectlError::new(
                ErrorKind::UnsupportedFlagForBackend,
                format!(
                    "build-comment posts the build link on a Gitea pull request; {id} is an OBS submit request"
                ),
            )),
            PullRequestRef::Gitea { .. } => {
                let body = build_comment_body(project, package, link, outcomes);
                self.comment(reference, &body, None, dry_run)
            }
        }
    }

    /// List the comments on a pull request, oldest first.
    pub fn comments(&self, reference: &PullRequestRef) -> Result<Vec<ReviewComment>, GeectlError> {
        match reference {
            PullRequestRef::Obs(id) => {
                let obs = self.obs.ok_or_else(missing_obs_arm)?;
                let comments = obs.list_comments(&id.to_string())?;
                Ok(comments
                    .iter()
                    .map(|comment| ReviewComment {
                        id: comment.id,
                        author: comment.who.clone(),
                        created: comment.when.clone(),
                        // Terminal control characters are stripped
                        // from the body: commenter text, rendered
                        // to the terminal.
                        body: strip_terminal_controls(&comment.body),
                        parent_id: comment.parent_id,
                        diff_target: comment.diff.as_ref().map(|diff| diff.target.clone()),
                        diff_file: comment.diff.as_ref().map(|diff| diff.file.clone()),
                        diff_line: comment.diff.as_ref().map(|diff| diff.line),
                    })
                    .collect())
            }
            PullRequestRef::Gitea {
                owner,
                repo,
                number,
            } => {
                let gitea = self.gitea.ok_or_else(missing_gitea_arm)?;
                let comments: Vec<GiteaComment> = gitea.pr_comments(owner, repo, *number)?;
                Ok(comments
                    .iter()
                    .map(|comment| ReviewComment {
                        id: comment.id,
                        author: comment
                            .user
                            .as_ref()
                            .map(|user| user.login.clone())
                            .unwrap_or_default(),
                        created: comment.created_at.clone().unwrap_or_default(),
                        // Terminal control characters are stripped
                        // from the body: commenter text, rendered
                        // to the terminal.
                        body: strip_terminal_controls(&comment.body),
                        parent_id: None,
                        diff_target: None,
                        diff_file: None,
                        diff_line: None,
                    })
                    .collect())
            }
        }
    }

    /// Resolve a Gitea pull request to its staging build coordinates:
    /// the OBS staging project and package the staging bot builds the
    /// pull request in, read from the bot's build-results badge link
    /// on the pull request. An OBS ref is refused: the staging read
    /// is a Gitea pull-request read. No badge link is `NotFound`:
    /// the bot has not staged the pull request — a user-namespace
    /// repo has no staging — never a guessed project. A bot comment
    /// with no badge link is a server error: the bot's format
    /// changed, and the gap belongs to the bots. The latest badge
    /// link wins, so a re-stage supersedes an older one.
    pub fn staging_coordinates(
        &self,
        reference: &PullRequestRef,
    ) -> Result<StagingCoordinates, GeectlError> {
        if let PullRequestRef::Obs(id) = reference {
            return Err(GeectlError::new(
                ErrorKind::UnsupportedFlagForBackend,
                format!(
                    "pr-build-status and pr-staging read a Gitea pull request; {id} is an OBS submit request"
                ),
            ));
        }
        let comments = self.comments(reference)?;
        let mut saw_bot_comment = false;
        let mut latest: Option<(u64, StagingCoordinates)> = None;
        for comment in &comments {
            if comment.author != STAGING_BOT_LOGIN {
                continue;
            }
            saw_bot_comment = true;
            if let Some(coords) = parse_staging_badge_link(&comment.body)? {
                if latest.as_ref().is_none_or(|(id, _)| comment.id > *id) {
                    latest = Some((comment.id, coords));
                }
            }
        }
        match latest {
            Some((_, coords)) => Ok(coords),
            None if saw_bot_comment => Err(GeectlError::new(
                ErrorKind::ServerError,
                format!(
                    "the staging bot commented on {reference} but none of its comments carries a build-results badge link ({STAGING_BADGE_URL_PREFIX}<project>/<package>): the bot's format changed"
                ),
            )),
            None => Err(GeectlError::new(
                ErrorKind::NotFound,
                format!(
                    "no staging-bot build comment on {reference}: the staging bot has not staged this pull request"
                ),
            )),
        }
    }

    /// Report the build status of a Gitea pull request's staged
    /// build: the judged verdict for the package the staging bot
    /// builds in the staging project, over `scope`, polling while
    /// the verdict is PENDING until `deadline_secs` passes (zero
    /// judges once). The coordinates come from
    /// [`Self::staging_coordinates`]; an OBS ref is refused there,
    /// and a missing OBS arm fails closed after the coordinates
    /// resolve. The verdict read is the existing
    /// [`ObsClient::build_verdict`]: no new OBS read.
    pub fn build_status(
        &self,
        reference: &PullRequestRef,
        scope: &VerdictScope,
        deadline_secs: u64,
    ) -> Result<PrBuildStatus, GeectlError> {
        let coordinates = self.staging_coordinates(reference)?;
        let obs = self.obs.ok_or_else(missing_obs_arm)?;
        let outcome = obs.build_verdict(
            &coordinates.project,
            &coordinates.package,
            scope,
            deadline_secs,
            false,
        )?;
        Ok(PrBuildStatus {
            coordinates,
            outcome,
        })
    }

    /// Report the staging-project state of a Gitea pull request:
    /// the staging coordinates with the staging project's
    /// build-results matrix for the staged package. The matrix
    /// read is the existing [`ObsClient::results`] with the
    /// per-package query (multibuild + locallink): no new OBS
    /// read.
    pub fn staging(&self, reference: &PullRequestRef) -> Result<PrStaging, GeectlError> {
        let coordinates = self.staging_coordinates(reference)?;
        let obs = self.obs.ok_or_else(missing_obs_arm)?;
        let query = ResultsQuery {
            package: Some(coordinates.package.clone()),
            multibuild: true,
            locallink: true,
            ..Default::default()
        };
        let results = obs.results(&coordinates.project, &query)?;
        Ok(PrStaging {
            coordinates,
            results,
        })
    }

    /// Ask reviewers to review a pull request. `reviewers`
    /// names the reviewers to ask (`@team` for a team). On
    /// Gitea the ask is the `requested_reviewers` POST: the
    /// request is recorded for any reviewer — asking a user
    /// other than the token owner is the normal case, the
    /// token-owner-only rule is the search filter, not this
    /// POST. A comment is refused on a Gitea ref: the POST
    /// carries no comment. On OBS each reviewer is asked with
    /// `add_review` by user, so a `@team` is refused there
    /// (ask a group with `request add-review --group`) and the
    /// comment is the required reason. A repeated name is asked
    /// once, and a reviewer with a pending review is not asked
    /// again — OBS records one review row per add, so either
    /// would leave duplicate pending reviews behind, and a
    /// retry after a half-applied ask would duplicate the
    /// reviewer the failed run already asked. Returns the asked
    /// names and the names skipped as already pending, or
    /// `None` in dry-run.
    pub fn request_review(
        &self,
        reference: &PullRequestRef,
        reviewers: &[String],
        comment: Option<&str>,
        dry_run: &DryRun,
    ) -> Result<Option<ReviewRequestOutcome>, GeectlError> {
        match reference {
            PullRequestRef::Obs(id) => {
                if reviewers.is_empty() {
                    return Err(GeectlError::new(
                        ErrorKind::InvalidInput,
                        format!("no reviewers to ask on submit request {id}"),
                    ));
                }
                let obs = self.obs.ok_or_else(missing_obs_arm)?;
                let reason = comment.unwrap_or_default();
                if !has_visible_content(reason) {
                    return Err(GeectlError::new(
                        ErrorKind::InvalidInput,
                        "a review needs a reason; an empty comment asks for a review that says nothing",
                    ));
                }
                // Dedupe before anything else: OBS records one
                // review row per add, so asking the same user twice
                // in one command leaves two pending reviews behind.
                let mut deduped: Vec<&str> = Vec::with_capacity(reviewers.len());
                for reviewer in reviewers {
                    if !deduped.contains(&reviewer.as_str()) {
                        deduped.push(reviewer.as_str());
                    }
                }
                // Validate every reviewer before the first mutation:
                // a team refused after earlier reviewers were already
                // asked would leave the ask half-applied while the
                // command reports failure.
                let mut targets = Vec::with_capacity(deduped.len());
                for reviewer in &deduped {
                    if let Some(team) = reviewer.strip_prefix('@') {
                        return Err(GeectlError::new(
                            ErrorKind::InvalidInput,
                            format!(
                                "cannot ask team {team} to review submit request {id}: ask a group with `request add-review --group`"
                            ),
                        ));
                    }
                    targets.push(ReviewTarget::new(Some(reviewer), None, None, None)?);
                }
                // Skip reviewers who already have a pending review:
                // a retry after a half-applied ask must not add a
                // second row for the reviewer the failed run already
                // asked. Only pending (`new`) reviews count: a review
                // that was accepted or declined is history, and
                // asking again after it is a fresh ask. This dedupes
                // sequential repeats and retries only: two runs whose
                // read-then-add sequences overlap can still each
                // add a row, because OBS has no conditional add.
                // Live only: a dry run performs no server read.
                let mut to_ask: Vec<(&str, &ReviewTarget)> =
                    deduped.iter().copied().zip(targets.iter()).collect();
                let mut skipped: Vec<String> = Vec::new();
                if !dry_run.enabled() {
                    let current = obs.show_request(&id.to_string())?;
                    let pending: Vec<&str> = current
                        .reviews
                        .iter()
                        .filter(|review| review.state == ReviewState::New)
                        .filter_map(|review| review.by_user.as_deref())
                        .collect();
                    let already: Vec<&str> = to_ask
                        .iter()
                        .map(|(reviewer, _)| *reviewer)
                        .filter(|reviewer| pending.contains(reviewer))
                        .collect();
                    if !already.is_empty() && already.len() == to_ask.len() {
                        let names = already.join(", ");
                        let verb = if already.len() == 1 { "has" } else { "have" };
                        return Err(GeectlError::new(
                            ErrorKind::InvalidInput,
                            format!(
                                "{names} already {verb} a pending review on submit request {id}"
                            ),
                        ));
                    }
                    skipped = already.iter().map(|name| (*name).to_string()).collect();
                    to_ask.retain(|(reviewer, _)| !pending.contains(reviewer));
                }
                let mut requested = Vec::with_capacity(to_ask.len());
                for (reviewer, target) in &to_ask {
                    obs.add_review(&id.to_string(), target, reason, dry_run)?;
                    requested.push((*reviewer).to_string());
                }
                if dry_run.enabled() {
                    return Ok(None);
                }
                Ok(Some(ReviewRequestOutcome { requested, skipped }))
            }
            PullRequestRef::Gitea {
                owner,
                repo,
                number,
            } => {
                if let Some(comment) = comment {
                    return Err(GeectlError::new(
                        ErrorKind::UnsupportedFlagForBackend,
                        format!(
                            "--comment {comment:?} does not apply to a Gitea pull request: the review request carries no comment"
                        ),
                    ));
                }
                let mut users = Vec::new();
                let mut teams = Vec::new();
                for reviewer in reviewers {
                    match reviewer.strip_prefix('@') {
                        Some("") => {
                            return Err(GeectlError::new(
                                ErrorKind::InvalidInput,
                                format!(
                                    "invalid reviewer {reviewer:?}: the team name after '@' must not be empty"
                                ),
                            ));
                        }
                        Some(team) => teams.push(team.to_string()),
                        None => users.push(reviewer.clone()),
                    }
                }
                let gitea = self.gitea.ok_or_else(missing_gitea_arm)?;
                let requested =
                    gitea.pr_review_request(owner, repo, *number, &users, &teams, dry_run)?;
                Ok(requested.map(|requested| ReviewRequestOutcome {
                    requested,
                    skipped: Vec::new(),
                }))
            }
        }
    }

    /// Cancel pending review requests on a pull request.
    /// `reviewers` names the reviewers to cancel (`@team` for a
    /// team); `all` cancels every pending request, minus
    /// `exclude`. `exclude` applies only with `all`, and `all`
    /// with `reviewers` is refused. A named reviewer with no
    /// pending request is an invalid input naming the reviewer:
    /// the server answers 204 even for a reviewer with no pending
    /// request, so the check runs client-side against the pending
    /// set. `--all` with nothing pending cancels nothing and
    /// returns an empty list. On an OBS ref the cancel fails
    /// closed: OBS has no request call that removes a reviewer —
    /// changereviewstate does not accept `obsoleted`, and a review
    /// reaches `obsoleted` only when its reviewer is removed from
    /// the project or package. Returns the cancelled names, or
    /// `None` in dry-run.
    pub fn cancel_review_request(
        &self,
        reference: &PullRequestRef,
        reviewers: &[String],
        all: bool,
        exclude: &[String],
        dry_run: &DryRun,
    ) -> Result<Option<Vec<String>>, GeectlError> {
        match reference {
            PullRequestRef::Obs(id) => Err(GeectlError::new(
                ErrorKind::InvalidInput,
                format!(
                    "cannot cancel a review request on submit request {id}: OBS has no request call that removes a reviewer"
                ),
            )),
            PullRequestRef::Gitea {
                owner,
                repo,
                number,
            } => {
                if !exclude.is_empty() && !all {
                    return Err(GeectlError::new(
                        ErrorKind::InvalidInput,
                        "--exclude applies only with --all",
                    ));
                }
                if all && !reviewers.is_empty() {
                    return Err(GeectlError::new(
                        ErrorKind::InvalidInput,
                        "--all and --reviewer cannot be combined",
                    ));
                }
                let gitea = self.gitea.ok_or_else(missing_gitea_arm)?;
                let reviews = gitea.pr_reviews(owner, repo, *number)?;
                let (users, teams) = resolve_cancel(
                    reviewers, all, exclude, &reviews, owner, repo, *number,
                )?;
                if users.is_empty() && teams.is_empty() {
                    return Ok(Some(Vec::new()));
                }
                gitea.pr_review_cancel_request(owner, repo, *number, &users, &teams, dry_run)
            }
        }
    }

    /// Merge a pull request. On OBS this accepts the submit
    /// request; on Gitea it merges the pull request. `comment` is
    /// the message left with the accept on OBS and the merge commit
    /// message on Gitea. `method` selects the Gitea merge style
    /// and is refused on an OBS ref: OBS has no merge style.
    /// `force` accepts past open reviews on OBS and is refused on
    /// a Gitea ref: the merge API takes no force flag. Returns the
    /// act outcome: the unified status after the merge, or the
    /// re-read failure folded in — the merge already landed, so a
    /// failed re-read never fails the merge.
    ///
    /// This is the bare accept/merge: it forwards nothing and
    /// cleans up nothing. [`merge_with_forward`](Self::merge_with_forward)
    /// is the full verb — the forward and the branch-home cleanup
    /// with it.
    pub fn merge(
        &self,
        reference: &PullRequestRef,
        comment: Option<&str>,
        method: Option<GiteaMergeMethod>,
        force: bool,
        dry_run: &DryRun,
    ) -> Result<ActOutcome, GeectlError> {
        match reference {
            PullRequestRef::Obs(id) => {
                if let Some(method) = method {
                    return Err(GeectlError::new(
                        ErrorKind::UnsupportedFlagForBackend,
                        format!(
                            "--method {} does not apply to an OBS submit request: OBS has no merge style",
                            method.as_str()
                        ),
                    ));
                }
                let obs = self.obs.ok_or_else(missing_obs_arm)?;
                obs.accept_request(&id.to_string(), comment.unwrap_or_default(), force, dry_run)?;
                Ok(self.status_after_act(reference, dry_run))
            }
            PullRequestRef::Gitea {
                owner,
                repo,
                number,
            } => {
                if force {
                    return Err(GeectlError::new(
                        ErrorKind::UnsupportedFlagForBackend,
                        "--force does not apply to a Gitea pull request: the merge API takes no force flag",
                    ));
                }
                let gitea = self.gitea.ok_or_else(missing_gitea_arm)?;
                gitea.pr_merge(owner, repo, *number, method, comment, dry_run)?;
                Ok(self.status_after_act(reference, dry_run))
            }
        }
    }

    /// Merge a pull request with the forward and the branch-home
    /// cleanup: the full verb the CLI performs, for library
    /// consumers that must not silently drop either. On OBS the
    /// merge accepts, then cleans up the branch homes it merged
    /// and forwards the accepted request to its link parent; on
    /// Gitea the forward is resolved and validated before the
    /// merge lands (a missing OBS credential, an ambiguous or
    /// unforwardable package, or a refused hop fails with the pull
    /// request still open), then the merge lands, the branch home
    /// is cleaned up, and the merged pull request is forwarded to
    /// its link parent. `options.forward` is the `--no-forward`
    /// switch (Gitea only; the OBS arm refuses it off and always
    /// forwards): with it off there is no preflight and no
    /// forward. A forward that
    /// fails after the merge landed is an error naming the landed
    /// merge: the merge stands, nothing is declined, and the
    /// forward stays retryable by a direct submit from the devel
    /// project. A cleanup that cannot run is never an error: it is
    /// reported in the outcome. In dry-run nothing merges, so
    /// nothing is forwarded either — the outcome records the
    /// forward as planned.
    pub fn merge_with_forward(
        &self,
        reference: &PullRequestRef,
        options: &MergeOptions<'_>,
        dry_run: &DryRun,
    ) -> Result<MergeOutcome, GeectlError> {
        match reference {
            PullRequestRef::Obs(id) => {
                if let Some(method) = options.method {
                    return Err(GeectlError::new(
                        ErrorKind::UnsupportedFlagForBackend,
                        format!(
                            "--method {} does not apply to an OBS submit request: OBS has no merge style",
                            method.as_str()
                        ),
                    ));
                }
                if !options.forward {
                    return Err(GeectlError::new(
                        ErrorKind::UnsupportedFlagForBackend,
                        "--no-forward does not apply to an OBS submit request: the merge always forwards after accepting",
                    ));
                }
                let obs = self.obs.ok_or_else(missing_obs_arm)?;
                let outcome =
                    self.merge(reference, options.comment, None, options.force, dry_run)?;
                // The cleanup runs with its own dry-run mode so its
                // plan lines stay with the cleanup outcome, like
                // the accept-time cleanup's — never in the merge's
                // own plan.
                let cleanup_dry_run = DryRun::new(dry_run.enabled()).with_debug(self.debug.clone());
                let cleanup = match obs.cleanup_accepted_request(&id.to_string(), &cleanup_dry_run)
                {
                    Ok(cleanup) => MergeCleanupOutcome::Obs(cleanup),
                    Err(err) => MergeCleanupOutcome::NotRun {
                        error: err.to_string(),
                    },
                };
                let cleanup_plan = cleanup_dry_run.plan();
                // The forward is unconditional on this arm:
                // `forward=false` is refused above, so the only
                // question left is dry-run or live.
                let forward = if dry_run.enabled() {
                    MergeForwardOutcome::Planned {
                        preflight_skipped: false,
                    }
                } else {
                    obs.forward_request(
                        &id.to_string(),
                        options.forward_message,
                        options.allow_missing_factory_deps,
                        dry_run,
                    )
                    .map(MergeForwardOutcome::Obs)
                    .map_err(|err| {
                        let message = format!("merged request {id}, but the forward failed: {err}");
                        err.with_context(message)
                    })?
                };
                Ok(MergeOutcome {
                    status: outcome.status,
                    reread_error: outcome.reread_error,
                    forward,
                    cleanup,
                    cleanup_plan,
                })
            }
            PullRequestRef::Gitea {
                owner,
                repo,
                number,
            } => {
                // The force refusal runs before the preflight, like
                // the CLI's: a refused merge does no forward reads.
                if options.force {
                    return Err(GeectlError::new(
                        ErrorKind::UnsupportedFlagForBackend,
                        "--force does not apply to a Gitea pull request: the merge API takes no force flag",
                    ));
                }
                // OBS credentials first: without them there is
                // nothing to verify the forward against, and the
                // Gitea reads must not run either — a
                // credential-less dry-run plans the forward
                // unverified. Live, the resolution fails fast on
                // missing credentials, so a live merge never
                // reaches the skip below.
                let mut preflight_skipped = false;
                if options.forward {
                    match self.obs {
                        Some(obs) if obs_ready(obs) => {
                            self.preflight_gitea_forward(
                                owner,
                                repo,
                                *number,
                                options.forward_message,
                                options.allow_missing_factory_deps,
                            )?;
                        }
                        _ => {
                            if dry_run.enabled() {
                                self.debug.emit("decision: skipping the forward preflight: no OBS credentials in dry-run, so the forward is planned unverified");
                                preflight_skipped = true;
                            } else {
                                return Err(GeectlError::new(
                                    ErrorKind::ConfigError,
                                    format!("cannot merge a Gitea pull request without OBS credentials {OBS_CREDENTIALS_HINT}: the forward cannot be validated before the merge")
                                ));
                            }
                        }
                    }
                }
                let outcome =
                    self.merge(reference, options.comment, options.method, false, dry_run)?;
                let cleanup_dry_run = DryRun::new(dry_run.enabled()).with_debug(self.debug.clone());
                let cleanup = self.merge_gitea_cleanup(reference, &cleanup_dry_run);
                let cleanup_plan = cleanup_dry_run.plan();
                let forward = if !options.forward {
                    MergeForwardOutcome::NotRequested
                } else if dry_run.enabled() {
                    MergeForwardOutcome::Planned { preflight_skipped }
                } else {
                    self.forward_gitea(
                        owner,
                        repo,
                        *number,
                        options.forward_message,
                        options.allow_missing_factory_deps,
                    )
                    .map(MergeForwardOutcome::Gitea)
                    .map_err(|err| {
                        let message = format!("merged {reference}, but the forward failed: {err}");
                        err.with_context(message)
                    })?
                };
                Ok(MergeOutcome {
                    status: outcome.status,
                    reread_error: outcome.reread_error,
                    forward,
                    cleanup,
                    cleanup_plan,
                })
            }
        }
    }

    /// Resolve and validate both arms of the Gitea forward before
    /// the merge lands: the pull request and its repo on Gitea,
    /// then the OBS package synced from the base repo and branch
    /// and its hop to the link parent. The hop is verified by
    /// running the forward itself in dry-run: it resolves and
    /// validates everything the live forward would, and files
    /// nothing. A failure here — a missing credential, an
    /// ambiguous package, a refused hop — aborts before the merge,
    /// with the pull request still open.
    fn preflight_gitea_forward(
        &self,
        owner: &str,
        repo: &str,
        number: u64,
        forward_message: Option<&str>,
        allowed_missing_factory_deps: &[String],
    ) -> Result<(), GeectlError> {
        let obs = self.obs.ok_or_else(missing_obs_arm)?;
        let inputs = self.gitea_forward_inputs(owner, repo, number, forward_message)?;
        let dry_run = DryRun::new(true).with_debug(self.debug.clone());
        let package = resolve_forward_package(
            obs,
            &inputs.repo_url,
            &inputs.base_owner,
            &inputs.base_repo,
            &inputs.base_branch,
            &inputs.default_branch,
        )?;
        if let Some((project, package)) = package {
            obs.forward_package(
                &project,
                &package,
                &inputs.description,
                Some(&inputs.forward_line),
                &inputs.changes_entry,
                allowed_missing_factory_deps,
                &dry_run,
            )?;
        }
        Ok(())
    }

    /// Forward a merged Gitea pull request: resolve the OBS package
    /// synced from the base repo and branch, and forward that
    /// package to its link parent. The pull request and repo come
    /// from [`gitea_forward_inputs`](Self::gitea_forward_inputs),
    /// shared with the preflight, so the forward cannot disagree
    /// with what was validated before the merge.
    fn forward_gitea(
        &self,
        owner: &str,
        repo: &str,
        number: u64,
        forward_message: Option<&str>,
        allowed_missing_factory_deps: &[String],
    ) -> Result<ForwardActionResult, GeectlError> {
        let obs = self.obs.ok_or_else(missing_obs_arm)?;
        let inputs = self.gitea_forward_inputs(owner, repo, number, forward_message)?;
        let dry_run = DryRun::new(false).with_debug(self.debug.clone());
        let package = resolve_forward_package(
            obs,
            &inputs.repo_url,
            &inputs.base_owner,
            &inputs.base_repo,
            &inputs.base_branch,
            &inputs.default_branch,
        )?;
        match package {
            Some((project, package)) => obs.forward_package(
                &project,
                &package,
                &inputs.description,
                Some(&inputs.forward_line),
                &inputs.changes_entry,
                allowed_missing_factory_deps,
                &dry_run,
            ),
            None => Ok(ForwardActionResult::Skipped {
                source: format!(
                    "{}/{}#{}",
                    inputs.base_owner, inputs.base_repo, inputs.base_branch
                ),
                reason: format!(
                    "no OBS package is synced from {}#{}",
                    inputs.repo_url, inputs.base_branch
                ),
                no_recorded_devel: None,
            }),
        }
    }

    /// Run the merge-time branch cleanup for the Gitea arm: resolve
    /// the OBS package synced from the merged pull request's head
    /// (the fork), then clean up that branch home through the
    /// shared per-source helper. The merge stands regardless: a
    /// cleanup that cannot run at all (no OBS credentials, the
    /// fork deleted, the head repo unreadable, an ambiguous sync)
    /// is reported as not run, never an error from this call —
    /// like the OBS arm's cleanup. A pull request whose head syncs
    /// no OBS package (not a geectl branch) has nothing to clean
    /// up: empty outcomes, the payload records the empty result.
    fn merge_gitea_cleanup(
        &self,
        reference: &PullRequestRef,
        dry_run: &DryRun,
    ) -> MergeCleanupOutcome {
        let not_run = |err: GeectlError| MergeCleanupOutcome::NotRun {
            error: err.to_string(),
        };
        // OBS credentials first: without them there is nothing to
        // resolve against, and the Gitea reads must not run either
        // — a credential-less dry-run plans without a server.
        // Live, the merge already landed, so missing credentials
        // report instead of failing: the merge stands either way.
        let obs = match self.obs {
            Some(obs) => obs,
            None => return not_run(missing_obs_arm()),
        };
        if !obs_ready(obs) {
            self.debug.emit("decision: skipping the merge-time branch cleanup: no OBS credentials in dry-run, so the home package cannot be resolved");
            return not_run(GeectlError::new(
                ErrorKind::ConfigError,
                format!("cannot clean up the branch home without OBS credentials {OBS_CREDENTIALS_HINT}")
            ));
        }
        let (owner, repo, number) = match reference {
            PullRequestRef::Gitea {
                owner,
                repo,
                number,
            } => (owner, repo, *number),
            PullRequestRef::Obs(_) => {
                return not_run(GeectlError::new(
                    ErrorKind::InternalError,
                    "merge_gitea_cleanup called on an OBS reference",
                ));
            }
        };
        let head = match self.gitea_merge_head_inputs(owner, repo, number) {
            Ok(Some(head)) => head,
            Ok(None) => {
                self.debug.emit("decision: skipping the merge-time branch cleanup: the merged pull request's head repo is gone, so no branch home can be resolved");
                return MergeCleanupOutcome::Gitea {
                    reference: reference.to_string(),
                    outcomes: Vec::new(),
                };
            }
            Err(err) => return not_run(err),
        };
        let outcome = match resolve_forward_package(
            obs,
            &head.repo_url,
            &head.owner,
            &head.repo,
            &head.branch,
            &head.default_branch,
        ) {
            Ok(Some((project, package))) => {
                Some(obs.cleanup_branch_source(&project, &package, dry_run))
            }
            Ok(None) => {
                self.debug.emit(&format!(
                    "decision: skipping the merge-time branch cleanup: no OBS package is synced from {}#{}",
                    head.repo_url, head.branch
                ));
                None
            }
            Err(err) => return not_run(err),
        };
        MergeCleanupOutcome::Gitea {
            reference: reference.to_string(),
            outcomes: outcome.into_iter().collect(),
        }
    }

    /// The Gitea side of the forward, resolved once and shared by
    /// the preflight and the forward itself, so the two cannot
    /// disagree on what the merge targeted: the merged pull
    /// request's base repo and branch, the repo's clone URL and
    /// default branch, and the forward description and `.changes`
    /// entry carried from the pull request's text — or the `-m` /
    /// `--forward-message` override for the `.changes` entry.
    fn gitea_forward_inputs(
        &self,
        owner: &str,
        repo: &str,
        number: u64,
        forward_message: Option<&str>,
    ) -> Result<GiteaForwardInputs, GeectlError> {
        let gitea = self.gitea.ok_or_else(missing_gitea_arm)?;
        let reference = PullRequestRef::Gitea {
            owner: owner.to_string(),
            repo: repo.to_string(),
            number,
        };
        let pr = gitea.pr_get(owner, repo, number)?;
        let repo = gitea.repo_get(owner, repo)?;
        let base_repo = pr.base.repo.as_ref().ok_or_else(|| {
            GeectlError::new(
                ErrorKind::ServerError,
                format!("the merged pull request {reference} names no base repository"),
            )
        })?;
        let (base_owner, base_repo_name) =
            parse_gitea_full_name(&base_repo.full_name, &reference.to_string())?;
        let base_branch = pr.base.branch.clone();
        let repo_url = repo
            .clone_url
            .strip_suffix(".git")
            .unwrap_or(&repo.clone_url);
        // The forward description carries the pull request's text:
        // the body when it has one, else the title, else nothing —
        // the forward line travels separately, so the forward
        // assembles the filed description from geectl's own line
        // and the pull request's text. An explicit `-m` override
        // replaces the `.changes` entry only: the description still
        // carries the pull request's text.
        let forward_line = ForwardLine::for_gitea_pull_request(
            &base_owner,
            &base_repo_name,
            number,
            &pr.user.login,
        );
        let body = pr.body.as_deref().unwrap_or("").trim();
        let title = pr.title.trim();
        let description = if !body.is_empty() {
            body.to_string()
        } else if !title.is_empty() {
            title.to_string()
        } else {
            String::new()
        };
        let changes_entry = match forward_message {
            Some(entry) => entry.to_string(),
            None if !body.is_empty() => body.to_string(),
            None if !title.is_empty() => title.to_string(),
            None => forward_line.as_str().to_string(),
        };
        Ok(GiteaForwardInputs {
            base_owner,
            base_repo: base_repo_name,
            base_branch,
            default_branch: repo.default_branch,
            repo_url: repo_url.to_string(),
            forward_line,
            description,
            changes_entry,
        })
    }

    /// The head side of a merged Gitea pull request: the fork repo
    /// and branch, and the repo's clone URL and default branch —
    /// the coordinates the merge-time cleanup resolves the branch
    /// home from, through the same scmsync lookup the forward uses
    /// for the base side. `None` when the fork the branch lived in
    /// is deleted — the pull request keeps its head label, but
    /// there is no repo to resolve a branch home from, so the
    /// cleanup has nothing to clean up.
    fn gitea_merge_head_inputs(
        &self,
        owner: &str,
        repo: &str,
        number: u64,
    ) -> Result<Option<GiteaMergeHeadInputs>, GeectlError> {
        let gitea = self.gitea.ok_or_else(missing_gitea_arm)?;
        let reference = PullRequestRef::Gitea {
            owner: owner.to_string(),
            repo: repo.to_string(),
            number,
        };
        let pr = gitea.pr_get(owner, repo, number)?;
        let head = match pr.head.repo.as_ref() {
            Some(head) => {
                let (head_owner, head_name) =
                    parse_gitea_full_name(&head.full_name, &reference.to_string())?;
                let repo = gitea.repo_get(&head_owner, &head_name)?;
                Some((head_owner, head_name, repo))
            }
            None => None,
        };
        let Some((head_owner, head_name, head_repo)) = head else {
            return Ok(None);
        };
        let repo_url = head_repo
            .clone_url
            .strip_suffix(".git")
            .unwrap_or(&head_repo.clone_url);
        Ok(Some(GiteaMergeHeadInputs {
            owner: head_owner,
            repo: head_name,
            branch: pr.head.branch.clone(),
            default_branch: head_repo.default_branch,
            repo_url: repo_url.to_string(),
        }))
    }

    /// Decline a pull request. On OBS this changes the request
    /// state to declined; on Gitea it closes the pull request —
    /// Gitea has no declined state, so the close is the whole act,
    /// and the outcome is recorded in the posted comment
    /// (`Declined: <reason>`, or `Declined.` when no reason was
    /// given), so it stays recoverable after the fact. Returns the
    /// act outcome: the unified status after the decline, or the
    /// re-read failure folded in — the decline already landed, so
    /// a failed re-read never fails the decline.
    pub fn decline(
        &self,
        reference: &PullRequestRef,
        comment: Option<&str>,
        dry_run: &DryRun,
    ) -> Result<ActOutcome, GeectlError> {
        match reference {
            PullRequestRef::Obs(id) => {
                let obs = self.obs.ok_or_else(missing_obs_arm)?;
                obs.decline_request(&id.to_string(), comment.unwrap_or_default(), dry_run)?;
                Ok(self.status_after_act(reference, dry_run))
            }
            PullRequestRef::Gitea {
                owner,
                repo,
                number,
            } => {
                self.close_gitea(owner, repo, *number, "Declined", comment, dry_run)?;
                Ok(self.status_after_act(reference, dry_run))
            }
        }
    }

    /// Withdraw a pull request. On OBS this revokes the request —
    /// the creator's withdrawal; on Gitea it closes the pull
    /// request, like `decline`: Gitea has no withdrawn state, so
    /// the close is the whole act, and the outcome is recorded in
    /// the posted comment (`Withdrawn: <reason>`, or `Withdrawn.`
    /// when no reason was given), so it stays recoverable after
    /// the fact. Returns the act outcome: the unified status
    /// after the withdrawal, or the re-read failure folded in —
    /// the withdrawal already landed, so a failed re-read never
    /// fails the withdrawal.
    pub fn withdraw(
        &self,
        reference: &PullRequestRef,
        comment: Option<&str>,
        dry_run: &DryRun,
    ) -> Result<ActOutcome, GeectlError> {
        match reference {
            PullRequestRef::Obs(id) => {
                let obs = self.obs.ok_or_else(missing_obs_arm)?;
                obs.revoke_request(&id.to_string(), comment.unwrap_or_default(), dry_run)?;
                Ok(self.status_after_act(reference, dry_run))
            }
            PullRequestRef::Gitea {
                owner,
                repo,
                number,
            } => {
                self.close_gitea(owner, repo, *number, "Withdrawn", comment, dry_run)?;
                Ok(self.status_after_act(reference, dry_run))
            }
        }
    }

    /// Reopen a pull request. On OBS this changes a declined
    /// request back to `new`; on Gitea it reopens the closed pull
    /// request. The live test pins the creator path: the creator
    /// declines, then reopens. Returns the act outcome: the
    /// unified status after the reopen, or the re-read failure
    /// folded in — the reopen already landed, so a failed re-read
    /// never fails the reopen.
    pub fn reopen(
        &self,
        reference: &PullRequestRef,
        dry_run: &DryRun,
    ) -> Result<ActOutcome, GeectlError> {
        match reference {
            PullRequestRef::Obs(id) => {
                let obs = self.obs.ok_or_else(missing_obs_arm)?;
                obs.change_state(&id.to_string(), RequestState::New, "", false, dry_run)?;
                Ok(self.status_after_act(reference, dry_run))
            }
            PullRequestRef::Gitea {
                owner,
                repo,
                number,
            } => {
                let gitea = self.gitea.ok_or_else(missing_gitea_arm)?;
                gitea.pr_reopen(owner, repo, *number, dry_run)?;
                Ok(self.status_after_act(reference, dry_run))
            }
        }
    }

    /// File a submission and return the filed handle plus the
    /// handles it superseded. The OBS arm files the payload —
    /// superseding the open submit requests for the payload's hop
    /// from the authenticated user — and the Gitea arm creates the
    /// pull request. `None` in dry-run: nothing was filed. The
    /// caller builds the target from the checkout: the backend
    /// kind recorded there decides the arm.
    pub fn submit(
        &self,
        target: &SubmitTarget,
        allowed_missing_factory_deps: &[String],
        dry_run: &DryRun,
    ) -> Result<Option<Submitted>, GeectlError> {
        match target {
            SubmitTarget::Obs(payload) => {
                let obs = self.obs.ok_or_else(missing_obs_arm)?;
                let filing = SrFiling::new(obs, dry_run)
                    .with_debug(self.debug.clone())
                    .with_scm_head(self.gitea.map(|gitea| gitea as &dyn ScmHead))
                    .with_scm_head_resolver(self.scm_head_resolver)
                    .with_allowed_missing_factory_deps(allowed_missing_factory_deps);
                let filed = filing.file(payload)?;
                let Some(filed) = filed else {
                    return Ok(None);
                };
                let id = validate_request_id(&filed.id)?;
                let mut superseded = Vec::new();
                for id in &filed.superseded {
                    superseded.push(PullRequestRef::Obs(validate_request_id(id)?));
                }
                Ok(Some(Submitted {
                    reference: PullRequestRef::Obs(id),
                    superseded,
                    provenance: None,
                    freshness: Some(filed.freshness),
                }))
            }
            SubmitTarget::Gitea {
                owner,
                repo,
                options,
            } => {
                let gitea = self.gitea.ok_or_else(missing_gitea_arm)?;
                let created = gitea.pr_create(owner, repo, options, dry_run)?;
                let Some(created) = created else {
                    return Ok(None);
                };
                // The create answer pins the filing's provenance:
                // the fork and branch the pull request came from,
                // the repo and branch it targets, and the instance
                // it was filed on. A create answer naming no repos
                // records no provenance, so the cleanup refuses the
                // record instead of trusting it.
                let provenance = match (&created.head.repo, &created.base.repo) {
                    (Some(head_repo), Some(base_repo)) => Some(SubmittedProvenance {
                        source_repo: head_repo.full_name.clone(),
                        source_branch: created.head.branch.clone(),
                        base_repo: base_repo.full_name.clone(),
                        base_branch: created.base.branch.clone(),
                        instance: gitea.base_url().to_string(),
                    }),
                    _ => None,
                };
                Ok(Some(Submitted {
                    reference: PullRequestRef::Gitea {
                        owner: owner.clone(),
                        repo: repo.clone(),
                        number: created.number,
                    },
                    superseded: Vec::new(),
                    provenance,
                    freshness: None,
                }))
            }
        }
    }

    /// File a maintenance update on the named forge: an OBS
    /// maintenance incident from the payload, or a Gitea pull
    /// request in the repo from the create options. One operation
    /// for both forges, mirroring [`Self::submit`]: the caller
    /// names the forge by constructing the target, and the
    /// returned handle records where it landed — an OBS request
    /// id or a `gitea:owner/repo#number` handle. A target for a
    /// forge whose arm is not configured fails closed naming the
    /// missing credentials, and the other arm is never touched.
    /// In dry-run nothing files (`submit_maintenance` returns
    /// `None`). The OBS arm supersedes the caller's own open
    /// incident for the same identity, like
    /// [`SrFiling::file_maintenance_incident`]; the Gitea arm
    /// verifies the base branch exists on the target repo before
    /// creating — a maintenance pull request targets a maintained
    /// branch, so a `--base` the target does not carry is refused
    /// as `InvalidInput` — and creates without superseding, so its
    /// list is empty. There
    /// is no freshness check on either arm: the incident filing
    /// performs none, and a Gitea pull request has no OBS
    /// freshness concept.
    pub fn submit_maintenance(
        &self,
        target: &MaintenanceTarget,
        dry_run: &DryRun,
    ) -> Result<Option<Submitted>, GeectlError> {
        match target {
            MaintenanceTarget::Obs(payload) => {
                let obs = self.obs.ok_or_else(missing_obs_arm)?;
                let filing = SrFiling::new(obs, dry_run).with_debug(self.debug.clone());
                let filed = filing.file_maintenance_incident(payload)?;
                let Some(filed) = filed else {
                    return Ok(None);
                };
                let id = validate_request_id(&filed.id)?;
                let mut superseded = Vec::new();
                for id in &filed.superseded {
                    superseded.push(PullRequestRef::Obs(validate_request_id(id)?));
                }
                Ok(Some(Submitted {
                    reference: PullRequestRef::Obs(id),
                    superseded,
                    provenance: None,
                    freshness: None,
                }))
            }
            MaintenanceTarget::Gitea {
                owner,
                repo,
                options,
            } => {
                let gitea = self.gitea.ok_or_else(missing_gitea_arm)?;
                verify_maintenance_base(gitea, owner, repo, &options.base)?;
                let created = gitea.pr_create(owner, repo, options, dry_run)?;
                let Some(created) = created else {
                    return Ok(None);
                };
                // The create answer pins the filing's provenance,
                // exactly as on `submit`: the fork and branch the
                // pull request came from, the repo and branch it
                // targets, and the instance it was filed on.
                let provenance = match (&created.head.repo, &created.base.repo) {
                    (Some(head_repo), Some(base_repo)) => Some(SubmittedProvenance {
                        source_repo: head_repo.full_name.clone(),
                        source_branch: created.head.branch.clone(),
                        base_repo: base_repo.full_name.clone(),
                        base_branch: created.base.branch.clone(),
                        instance: gitea.base_url().to_string(),
                    }),
                    _ => None,
                };
                Ok(Some(Submitted {
                    reference: PullRequestRef::Gitea {
                        owner: owner.clone(),
                        repo: repo.clone(),
                        number: created.number,
                    },
                    superseded: Vec::new(),
                    provenance,
                    freshness: None,
                }))
            }
        }
    }

    /// File a submission from the checkout, resolving the arm
    /// from the checkout backend: the OBS arm files a submit
    /// request, the Gitea arm opens a pull request. The caller
    /// passes the filing in backend-neutral form and the token
    /// and SSH key for the Gitea pre-filing fetch (`None` when
    /// the caller resolved none; a live git-backed filing
    /// without either fails closed). The OBS arm's freshness
    /// refusal and the Gitea
    /// arm's target verification run before anything files, as
    /// they do from the CLI. Returns what was filed — or would
    /// be filed in dry-run — and the target it resolved, for the
    /// caller to render the plan from.
    pub fn submit_from_checkout(
        &self,
        wc: &WorkingCopy,
        filing: &SubmitFiling,
        gitea_token: Option<&str>,
        gitea_ssh_key: Option<&Path>,
        dry_run: &DryRun,
    ) -> Result<SubmitOutcome, GeectlError> {
        match wc.backend {
            Backend::Obs => {
                let target = obs_submit_target(wc, filing)?;
                let obs = self.obs.ok_or_else(missing_obs_arm)?;
                refuse_not_submittable_obs(wc, obs)?;
                let submitted =
                    self.submit(&target, &filing.allow_missing_factory_deps, dry_run)?;
                Ok(SubmitOutcome { submitted, target })
            }
            Backend::Git => {
                let gitea = self.gitea.ok_or_else(missing_gitea_arm)?;
                let base_url = gitea.base_url();
                validate_gitea_base(base_url)?;
                let parts = git_submit_parts(Some(wc), filing, base_url)?;
                let repo_explicit = parts.repo.is_some();
                let target = resolve_git_submit_target(parts, gitea)?;
                let SubmitTarget::Gitea {
                    owner,
                    repo,
                    options,
                } = &target
                else {
                    return Err(GeectlError::new(
                        ErrorKind::InternalError,
                        "the resolved git submit target is not a Gitea target",
                    ));
                };
                let verification = GitTargetVerification {
                    client: gitea,
                    instance_url: base_url,
                    owner: owner.as_str(),
                    repo: repo.as_str(),
                    base: options.base.as_str(),
                    repo_explicit,
                };
                let auth = match (gitea_token, gitea_ssh_key) {
                    (None, None) => None,
                    (token, key) => Some(GiteaAuth {
                        token,
                        url: base_url,
                        ssh_key: key,
                    }),
                };
                refuse_not_submittable_git(wc, auth.as_ref(), Some(&verification), dry_run)?;
                let submitted = self.submit(&target, &[], dry_run)?;
                Ok(SubmitOutcome { submitted, target })
            }
        }
    }

    /// Open a Gitea pull request from the flags alone, with no
    /// working copy: `--repo`, `--head` and `--base` name
    /// everything the filing needs, so tooling that prepares the
    /// pool branch with plain git (sync a branch, push it to the
    /// fork, open the PR) files without a geectl checkout record.
    /// The flags are the source of truth: a bare `--head` is
    /// refused — without a working copy there is no origin to
    /// qualify it with — and the head's fork, the head branch,
    /// and the base are verified against the target before
    /// anything files, like the checkout path verifies its origin
    /// and fork. Live, a
    /// token is required: the create is an authenticated API
    /// call, and there is no origin fetch for an SSH key to
    /// authenticate. In dry-run the plan reads the fork and the
    /// base but files nothing, like the checkout path.
    pub fn submit_git_from_flags(
        &self,
        filing: &SubmitFiling,
        dry_run: &DryRun,
    ) -> Result<SubmitOutcome, GeectlError> {
        let gitea = self.gitea.ok_or_else(missing_gitea_arm)?;
        let base_url = gitea.base_url();
        validate_gitea_base(base_url)?;
        for (flag, value) in [
            ("--repo", &filing.repo),
            ("--head", &filing.head),
            ("--base", &filing.base),
        ] {
            if value.is_none() {
                return Err(GeectlError::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "{flag} is required to open a Gitea pull request without a working copy: pass --repo, --head and --base"
                    ),
                ));
            }
        }
        // The flags validate before any credential resolution: the
        // parts build parses --repo, refuses a bare head and refuses
        // a factory base, all pure — so a malformed flag reports
        // InvalidInput even with no token configured, like the CLI
        // pre-validation does. The token gate sits after the
        // resolve, never before it.
        let parts = git_submit_parts(None, filing, base_url)?;
        if !dry_run.enabled() && !gitea.has_auth() {
            return Err(GeectlError::new(
                ErrorKind::ConfigError,
                "a git-backed submit needs a Gitea token (GEECTL_GITEA_TOKEN or GEECTL_GITEA_TOKEN_FILE)",
            ));
        }
        // The parts build already validated the head shape through
        // this same split, so it only re-validates here — the
        // shape refusal for this path lives in git_submit_parts.
        let (head_owner, head_branch) = split_flags_head(&parts.head)
            .map(|(owner, branch)| (owner.to_string(), branch.to_string()))?;
        let target = resolve_git_submit_target(parts, gitea)?;
        let SubmitTarget::Gitea {
            owner,
            repo,
            options,
        } = &target
        else {
            return Err(GeectlError::new(
                ErrorKind::InternalError,
                "the resolved git submit target is not a Gitea target",
            ));
        };
        verify_flags_submit_target(gitea, owner, repo, &head_owner, &head_branch, &options.base)?;
        let submitted = self.submit(&target, &[], dry_run)?;
        Ok(SubmitOutcome { submitted, target })
    }

    /// The unified status after an act: the act answers only a
    /// status (OBS) or an empty body (Gitea merge), so the record
    /// is re-read, like `comment` re-reads the posted comment.
    /// A failed re-read is folded into the outcome, never
    /// propagated: the act already landed, so the re-read failure
    /// must not report the act as failed, and on the merge path
    /// it must not abort the forward or the cleanup that follow.
    /// The failure goes on the debug channel too, so a queue
    /// reading the debug log sees it.
    fn status_after_act(&self, reference: &PullRequestRef, dry_run: &DryRun) -> ActOutcome {
        if dry_run.enabled() {
            return ActOutcome {
                status: None,
                reread_error: None,
            };
        }
        match self.show(reference) {
            Ok(pr) => ActOutcome {
                status: Some(pr.status),
                reread_error: None,
            },
            Err(err) => {
                self.debug.emit(&format!(
                    "status re-read after act on {reference} failed: {err}"
                ));
                ActOutcome {
                    status: None,
                    reread_error: Some(err.to_string()),
                }
            }
        }
    }

    /// Close a Gitea pull request, recording which close it is
    /// in the posted comment: the close carries no reason of its
    /// own, and Gitea has no declined/withdrawn state, so the
    /// outcome is written in parseable form — `{outcome}:
    /// <reason>`, the outcome alone when no reason was given —
    /// and stays recoverable from the issue comments after the
    /// fact. The close runs first and the comment after it: a
    /// failed close posts no comment, so no false outcome ever
    /// lands on an open pull request and a retry posts the
    /// comment once. A comment that fails after the close landed
    /// is an error naming the landed close.
    fn close_gitea(
        &self,
        owner: &str,
        repo: &str,
        number: u64,
        outcome: &str,
        comment: Option<&str>,
        dry_run: &DryRun,
    ) -> Result<Option<GiteaIssue>, GeectlError> {
        let gitea = self.gitea.ok_or_else(missing_gitea_arm)?;
        let body = match comment.map(str::trim).filter(|comment| !comment.is_empty()) {
            Some(reason) => format!("{outcome}: {reason}"),
            None => format!("{outcome}."),
        };
        let closed = gitea.pr_close(owner, repo, number, dry_run)?;
        gitea.pr_comment_add(owner, repo, number, &body, dry_run)
            .map_err(|err| {
                GeectlError::new(
                    err.kind(),
                    format!(
                        "closed pull request {owner}/{repo}#{number}, but posting the outcome comment failed: {err}"
                    ),
                )
            })?;
        Ok(closed)
    }

    /// Act on the review asked of `target` with `state`: the OBS
    /// arm changes the review state, the Gitea arm posts the
    /// review event.
    fn set_review_state(
        &self,
        reference: &PullRequestRef,
        target: Option<&ReviewTarget>,
        state: ReviewState,
        message: Option<&str>,
        commit: Option<&str>,
        dry_run: &DryRun,
    ) -> Result<Option<ReviewOpinion>, GeectlError> {
        match reference {
            PullRequestRef::Obs(id) => {
                if let Some(commit) = commit {
                    return Err(GeectlError::new(
                        ErrorKind::UnsupportedFlagForBackend,
                        format!(
                            "--commit {commit} does not apply to a submit request: OBS reviews are not pinned to a commit"
                        ),
                    ));
                }
                let obs = self.obs.ok_or_else(missing_obs_arm)?;
                let target = self.resolve_obs_target(obs, target)?;
                obs.change_review_state(
                    &id.to_string(),
                    state,
                    &target,
                    message.unwrap_or_default(),
                    dry_run,
                )?;
                if dry_run.enabled() {
                    return Ok(None);
                }
                Ok(Some(ReviewOpinion {
                    reviewer: target.describe(),
                    team_id: None,
                    group: target.by_group.clone(),
                    state: OpinionState::from(state),
                    comment: message.unwrap_or_default().to_string(),
                    when: None,
                }))
            }
            PullRequestRef::Gitea {
                owner,
                repo,
                number,
            } => {
                let gitea = self.gitea.ok_or_else(missing_gitea_arm)?;
                refuse_gitea_target(target)?;
                let event = match state {
                    ReviewState::Accepted => GiteaReviewEvent::Approve,
                    ReviewState::Declined => GiteaReviewEvent::RequestChanges,
                    _ => {
                        return Err(GeectlError::new(
                            ErrorKind::InvalidInput,
                            "a review state change on a pull request is approve or request-changes",
                        ));
                    }
                };
                // Best-effort pin, not a guarantee: the head is read
                // here and the review posts after it, so a push
                // landing between the read and the post is not
                // caught — the server records the commit_id it is
                // given. Re-read the head after approving if the
                // exact commit matters.
                if let Some(commit) = commit {
                    validate_commit_sha(commit)?;
                    let head = gitea.pr_get(owner, repo, *number)?.head.sha;
                    if head != commit {
                        return Err(GeectlError::new(
                            ErrorKind::InvalidInput,
                            format!(
                                "refusing to record the review on pull request {owner}/{repo}#{number}: --commit {commit} is not the current head {head} — re-read the diff and approve the new head"
                            ),
                        ));
                    }
                }
                let review =
                    gitea.pr_review(owner, repo, *number, event, message, commit, dry_run)?;
                review
                    .map(|review| opinion_from_gitea_review(&review))
                    .transpose()
            }
        }
    }

    /// The review target for an OBS act: the caller's target when
    /// it names one, else the acting user from the OBS Basic
    /// credentials. No target and no username is a configuration
    /// error naming the missing credentials, not a review acted on
    /// as nobody: an API token carries no username.
    fn resolve_obs_target(
        &self,
        obs: &ObsClient,
        target: Option<&ReviewTarget>,
    ) -> Result<ReviewTarget, GeectlError> {
        if let Some(target) = target {
            return Ok(target.clone());
        }
        match obs.credentials().username() {
            Some(user) => ReviewTarget::new(Some(user), None, None, None),
            None => Err(GeectlError::new(
                ErrorKind::ConfigError,
                "cannot approve or request changes on a submit request without a review target or an OBS username — an API token carries no username (pass a target, or unset the OBS API key first and set GEECTL_OBS_USERNAME + GEECTL_OBS_PASSWORD or GEECTL_OBS_PASSWORD_FILE)",
            )),
        }
    }
}

/// The options for the full merge ([`PullRequestClient::merge_with_forward`]):
/// the bare accept/merge plus the forward and the branch-home cleanup.
#[derive(Debug, Clone, Copy)]
pub struct MergeOptions<'a> {
    /// The message left with the accept on OBS and the merge commit
    /// message on Gitea.
    pub comment: Option<&'a str>,
    /// The Gitea merge style; refused on an OBS ref.
    pub method: Option<GiteaMergeMethod>,
    /// Accept past open reviews on OBS; refused on a Gitea ref.
    pub force: bool,
    /// Forward after the merge lands. The OBS arm always forwards;
    /// on Gitea this is the `--no-forward` switch, off when the
    /// caller passes it.
    pub forward: bool,
    /// The `.changes` entry for the forwarded request, overriding
    /// the default; `-m` / `--forward-message` on the CLI.
    pub forward_message: Option<&'a str>,
    /// Dep names the forward may allow to be missing from Factory
    /// (`--allow-missing-factory-dep` on the CLI): the forward
    /// files the same new-dep check as `request file`, so a false
    /// refusal there needs the same override.
    pub allow_missing_factory_deps: &'a [String],
}

/// The outcome of a pull-request act (merge, decline, withdraw,
/// reopen): the unified status after the act, plus a re-read
/// failure folded in instead of reported as the act failing. The
/// act already landed when the re-read runs, so a failed re-read
/// never fails the act: the caller learns the act landed and the
/// status could not be re-read. `None` status with no error is
/// the dry-run outcome: nothing changed, so there is nothing to
/// re-read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActOutcome {
    /// The unified status after the act, or `None` in dry-run
    /// and when the re-read failed.
    pub status: Option<PullRequestStatus>,
    /// The re-read failure, when the act landed but the status
    /// could not be re-read.
    pub reread_error: Option<String>,
}

/// The outcome of the full merge: the status after the merge, what
/// the forward did, and what the branch-home cleanup did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeOutcome {
    /// The unified status after the merge, or `None` in dry-run.
    pub status: Option<PullRequestStatus>,
    /// The re-read failure, when the merge landed but the status
    /// could not be re-read: folded in, never the merge failing.
    pub reread_error: Option<String>,
    /// What the forward did.
    pub forward: MergeForwardOutcome,
    /// What the branch-home cleanup did.
    pub cleanup: MergeCleanupOutcome,
    /// The dry-run plan lines the cleanup recorded, in order. The
    /// cleanup runs with its own dry-run mode so its lines stay
    /// with the cleanup payload, like the accept-time cleanup's;
    /// empty live, and empty in dry-run when nothing was planned.
    pub cleanup_plan: Vec<String>,
}

/// What the merge-time forward did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeForwardOutcome {
    /// No forward was requested (`--no-forward` on Gitea).
    NotRequested,
    /// The forward was planned but not run (dry-run): nothing was
    /// filed. `preflight_skipped` is set on the Gitea arm when no
    /// OBS credentials were available to verify the forward
    /// against — the forward is planned unverified.
    Planned { preflight_skipped: bool },
    /// The OBS forward result: one outcome per submit action.
    Obs(ForwardResult),
    /// The Gitea forward result: the single forward action.
    Gitea(ForwardActionResult),
}

/// What the merge-time branch-home cleanup did. A cleanup that
/// cannot run at all is reported, never an error: the merge stands
/// regardless.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeCleanupOutcome {
    /// The cleanup did not run; the error says why.
    NotRun { error: String },
    /// The OBS cleanup: one outcome per distinct submit source.
    Obs(AcceptCleanup),
    /// The Gitea cleanup: the outcomes for the package synced from
    /// the merged pull request's head — empty when the head syncs
    /// no OBS package.
    Gitea {
        /// The merged pull request, by its handle.
        reference: String,
        /// One outcome for the resolved branch home, when one was.
        outcomes: Vec<AcceptCleanupOutcome>,
    },
}

/// The Gitea side of the forward: the merged pull request's base
/// repo and branch, the repo's clone URL and default branch, and
/// the forward description and `.changes` entry.
struct GiteaForwardInputs {
    base_owner: String,
    base_repo: String,
    base_branch: String,
    default_branch: String,
    repo_url: String,
    forward_line: ForwardLine,
    description: String,
    changes_entry: String,
}

/// The head side of a merged Gitea pull request: the fork repo and
/// branch, and the repo's clone URL and default branch.
struct GiteaMergeHeadInputs {
    owner: String,
    repo: String,
    branch: String,
    default_branch: String,
    repo_url: String,
}

/// Whether the OBS arm carries credentials that can act: a Basic
/// pair or a Bearer token. `Credentials::None` reads public data
/// only and cannot file, forward, or clean up.
fn obs_ready(obs: &ObsClient) -> bool {
    matches!(
        obs.credentials(),
        Credentials::Basic { .. } | Credentials::Bearer { .. }
    )
}

/// Resolve the OBS package synced from a Gitea repo and branch:
/// search OBS packages by the scmsync repo URL, then verify each
/// hit against its own scmsync — the search is a prefix match, so
/// a repo name that prefixes another matches both, and only a hit
/// whose parsed scmsync names this repo and branch is the package.
/// A second search by package name discovers Factory packages,
/// whose meta carries no `<scmsync>` for the prefix search to
/// see; a hit the prefix search already found is verified once,
/// not twice. The scmsync read falls back to the package's
/// `_scmsync.obsinfo` when the meta carries none, so a Factory
/// package still verifies. The name arm searches by package name
/// alone, so its hits verify by owner/repo only — the same
/// owner/repo on another Gitea host would match and forward to
/// the wrong project, so the host must match the repo URL's host
/// too, case-insensitively: DNS names do not differ by case. A hit
/// with no branch named tracks the repo's default
/// branch; a hit whose fragment pins a commit still tracks the
/// branch its `trackingbranch` names, or the default branch when
/// no tracking branch is named. No hit is `None` (nothing to
/// forward); more than one distinct package is an error — the
/// forward must not guess which one the merge targeted. A hit
/// whose scmsync does not parse is skipped, not an error: it
/// cannot be verified as this repo, and the search prefix alone
/// does not prove it is. A hit whose `_scmsync.obsinfo` is present
/// but unusable is skipped the same way: it cannot be verified as
/// this repo either, and one malformed record must not abort the
/// forward for the other hits. Any other read error aborts the
/// forward.
fn resolve_forward_package(
    obs: &ObsClient,
    repo_url: &str,
    owner: &str,
    repo: &str,
    branch: &str,
    default_branch: &str,
) -> Result<Option<(String, String)>, GeectlError> {
    // The expected host is parsed before any search: a repo URL
    // that does not parse as owner/repo fails fast, with no
    // wasted reads — and the authority check below then applies
    // to every candidate both arms find.
    let expected_authority = parse_scmsync_url(repo_url)?.authority;
    let mut candidates = obs.search_packages_by_scmsync(repo_url)?;
    // The name arm discovers Factory packages, whose meta carries
    // no `<scmsync>` for the prefix search to see; a hit the
    // prefix search already found is verified once, not twice.
    for found in obs.search_packages_by_name(repo)? {
        if !candidates
            .iter()
            .any(|hit| hit.project == found.project && hit.name == found.name)
        {
            candidates.push(found);
        }
    }
    // The name arm searches by package name alone, so its hits
    // verify by owner/repo only — unlike the prefix arm, whose
    // search term names the host. The same owner/repo on another
    // Gitea host (or a test instance) would match and forward to
    // the wrong project, so the host must match the PR's repo
    // host too, case-insensitively: DNS names do not differ by
    // case.
    let mut matched: Vec<(String, String)> = Vec::new();
    for candidate in &candidates {
        let meta = obs.package_meta_authenticated(&candidate.project, &candidate.name)?;
        let Some(scmsync) =
            obs.package_scmsync_for_forward(meta.scmsync, &candidate.project, &candidate.name)?
        else {
            continue;
        };
        let Ok(parsed) = parse_scmsync_url(&scmsync) else {
            continue;
        };
        if parsed.owner != owner || parsed.repo != repo {
            continue;
        }
        if !parsed.authority.eq_ignore_ascii_case(&expected_authority) {
            continue;
        }
        if !scmsync_branch_matches(&parsed, branch, default_branch) {
            continue;
        }
        let found = (candidate.project.clone(), candidate.name.clone());
        if !matched.contains(&found) {
            matched.push(found);
        }
    }
    match matched.len() {
        0 => Ok(None),
        1 => Ok(matched.into_iter().next()),
        _ => Err(GeectlError::new(
            ErrorKind::InvalidInput,
            format!(
                "more than one OBS package is synced from {repo_url}#{branch}: {}; refusing to guess which one the merge targeted",
                matched
                    .iter()
                    .map(|(project, package)| format!("{project}/{package}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )),
    }
}

/// Whether a parsed scmsync URL tracks `branch`: the fragment
/// wins — when it names a branch, only that branch matches, and
/// the tracking branch does not. When the fragment pins a commit
/// instead, it names no branch at all: the tracking branch
/// matches when one is named, else the repo's default branch —
/// the sync follows the default branch when no branch is named
/// anywhere, pinned or not. With neither a fragment nor a
/// tracking branch, the package tracks the repo's default branch.
fn scmsync_branch_matches(parsed: &ScmsyncUrl, branch: &str, default_branch: &str) -> bool {
    match &parsed.branch {
        Some(fragment) if looks_like_commit_sha(fragment) => match &parsed.tracking_branch {
            Some(tracked) => tracked.as_str() == branch,
            None => branch == default_branch,
        },
        Some(fragment) => fragment.as_str() == branch,
        None => branch == default_branch,
    }
}

/// Split a Gitea `full_name` into its owner and repo: exactly one
/// non-empty owner/repo pair. Anything else is malformed server
/// data — a merged pull request always names its base repo this
/// way — so it maps to `ServerError`, never `InvalidInput`: the
/// caller did not supply the name.
fn parse_gitea_full_name(
    full_name: &str,
    reference: &str,
) -> Result<(String, String), GeectlError> {
    let mut parts = full_name.split('/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(owner), Some(repo), None) if !owner.is_empty() && !repo.is_empty() => {
            Ok((owner.to_string(), repo.to_string()))
        }
        _ => Err(GeectlError::new(
            ErrorKind::ServerError,
            format!(
                "the merged pull request {reference} names a malformed base repository {full_name:?}: expected one owner/repo pair"
            ),
        )),
    }
}

/// A `--commit` pin must be a full commit SHA in lowercase: 40
/// hexadecimal characters on a SHA-1 repo, 64 on a SHA-256 one.
/// Server SHAs are lowercase and the head compare is
/// case-sensitive, so an uppercase value can never match a head;
/// it is refused as malformed instead of reported as a moved head.
fn validate_commit_sha(commit: &str) -> Result<(), GeectlError> {
    let hex = commit
        .chars()
        .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c));
    if hex && (commit.len() == 40 || commit.len() == 64) {
        return Ok(());
    }
    Err(GeectlError::new(
        ErrorKind::InvalidInput,
        format!(
            "--commit {commit} is not a full commit SHA: expected 40 or 64 lowercase hexadecimal characters"
        ),
    ))
}

/// A review target on a Gitea ref is refused: a Gitea review is
/// always acted on as the token owner, so a --user/--group/
/// --project/--package flag names a target the backend cannot
/// act as. The error names the flag.
fn refuse_gitea_target(target: Option<&ReviewTarget>) -> Result<(), GeectlError> {
    let Some(target) = target else {
        return Ok(());
    };
    if let Some(user) = &target.by_user {
        return Err(GeectlError::new(
            ErrorKind::UnsupportedFlagForBackend,
            format!(
                "--user {user} does not apply to a Gitea pull request: a Gitea review is acted on as the token owner"
            ),
        ));
    }
    if let Some(group) = &target.by_group {
        return Err(GeectlError::new(
            ErrorKind::UnsupportedFlagForBackend,
            format!(
                "--group {group} does not apply to a Gitea pull request: a Gitea review is acted on as the token owner"
            ),
        ));
    }
    if let Some(project) = &target.by_project {
        return Err(GeectlError::new(
            ErrorKind::UnsupportedFlagForBackend,
            format!(
                "--project {project} does not apply to a Gitea pull request: a Gitea review is acted on as the token owner"
            ),
        ));
    }
    if let Some(package) = &target.by_package {
        return Err(GeectlError::new(
            ErrorKind::UnsupportedFlagForBackend,
            format!(
                "--package {package} does not apply to a Gitea pull request: a Gitea review is acted on as the token owner"
            ),
        ));
    }
    Ok(())
}

/// One Gitea review as the unified opinion: a user review reads
/// as the reviewer login, a team review as @<team name> carrying
/// the team's numeric id — the address of the membership read
/// that proves the acting identity holds the ask.
fn opinion_from_gitea_review(review: &GiteaReview) -> Result<ReviewOpinion, GeectlError> {
    let reviewer = match (&review.user, &review.team) {
        (Some(user), _) => user.login.clone(),
        (None, Some(team)) => format!("@{}", team.name),
        (None, None) => String::new(),
    };
    Ok(ReviewOpinion {
        reviewer,
        team_id: review.team.as_ref().map(|team| team.id),
        group: None,
        state: OpinionState::from_gitea(&review.state, review.dismissed)?,
        // Terminal control characters are stripped from the
        // review comment: reviewer text, rendered to the terminal.
        comment: strip_terminal_controls(review.body.as_deref().unwrap_or_default()),
        when: review.submitted_at.clone(),
    })
}

/// One pending team review request: the team's numeric id and
/// name. The id is the address of the membership read; the name
/// is the wire spelling the cancel call sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingTeam {
    /// The team's numeric id.
    pub id: i64,
    /// The team's name, as the server spells it.
    pub name: String,
}

/// The pending review requests on a Gitea pull request: the users
/// and teams with a `REQUEST_REVIEW` entry, in server order. A
/// team carries its numeric id as well as its name, so the
/// membership read has an address.
fn pending_review_requests(reviews: &[GiteaReview]) -> (Vec<String>, Vec<PendingTeam>) {
    let mut users = Vec::new();
    let mut teams = Vec::new();
    for review in reviews {
        if review.state != "REQUEST_REVIEW" {
            continue;
        }
        if let Some(user) = &review.user {
            users.push(user.login.clone());
        }
        if let Some(team) = &review.team {
            teams.push(PendingTeam {
                id: team.id,
                name: team.name.clone(),
            });
        }
    }
    (users, teams)
}

/// Dedupe resolved names, preserving server order: a reviewer
/// named twice (`--reviewer bob --reviewer BOB`) resolves to one
/// entry, not two identical names in the DELETE body.
fn dedup_cancel_names(names: Vec<String>) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    names
        .into_iter()
        .filter(|name| {
            if seen.iter().any(|seen| seen.eq_ignore_ascii_case(name)) {
                false
            } else {
                seen.push(name.clone());
                true
            }
        })
        .collect()
}

/// Resolve a cancel against the pending set: `all` takes every
/// pending request minus `exclude`, a named list takes exactly
/// those reviewers. A name with `@` matches a team, a bare name
/// a user; matching ignores case, and the result carries the
/// server's spelling. A named reviewer with no pending request
/// is an invalid input naming the reviewer.
fn resolve_cancel(
    reviewers: &[String],
    all: bool,
    exclude: &[String],
    reviews: &[GiteaReview],
    owner: &str,
    repo: &str,
    number: u64,
) -> Result<(Vec<String>, Vec<String>), GeectlError> {
    let (pending_users, pending_teams) = pending_review_requests(reviews);
    let excluded = |name: &str, is_team: bool| {
        exclude.iter().any(|entry| {
            if is_team {
                entry
                    .strip_prefix('@')
                    .unwrap_or(entry)
                    .eq_ignore_ascii_case(name)
            } else {
                !entry.starts_with('@') && entry.eq_ignore_ascii_case(name)
            }
        })
    };
    if all {
        let users = pending_users
            .into_iter()
            .filter(|user| !excluded(user, false))
            .collect();
        let teams = pending_teams
            .into_iter()
            .filter(|team| !excluded(&team.name, true))
            .map(|team| team.name)
            .collect();
        return Ok((dedup_cancel_names(users), dedup_cancel_names(teams)));
    }
    let mut users = Vec::new();
    let mut teams = Vec::new();
    for reviewer in reviewers {
        match reviewer.strip_prefix('@') {
            Some(team) => match pending_teams
                .iter()
                .find(|pending| pending.name.eq_ignore_ascii_case(team))
            {
                Some(pending) => teams.push(pending.name.clone()),
                None => {
                    return Err(GeectlError::new(
                        ErrorKind::InvalidInput,
                        format!(
                            "{reviewer} has no pending review request on {owner}/{repo}#{number}"
                        ),
                    ));
                }
            },
            None => match pending_users
                .iter()
                .find(|pending| pending.eq_ignore_ascii_case(reviewer))
            {
                Some(pending) => users.push(pending.clone()),
                None => {
                    return Err(GeectlError::new(
                        ErrorKind::InvalidInput,
                        format!(
                            "{reviewer} has no pending review request on {owner}/{repo}#{number}"
                        ),
                    ));
                }
            },
        }
    }
    Ok((dedup_cancel_names(users), dedup_cancel_names(teams)))
}

/// The OBS states a unified-state filter reads as: `Open` reads
/// `new`/`review`, `Merged` reads `accepted`, `Closed` reads
/// `declined` (a closed PR reads as declined on OBS, which has no
/// `closed` state of its own), the rest read as themselves.
/// `None` is the search default — new/review/declined — so an
/// empty filter leaves the search unset. A closed filter never
/// reaches this mapping through search: `PullRequestSearch::validate`
/// rejects it when the OBS arm is in scope, so the search never
/// returns declined items for a closed query.
fn obs_states_for(states: &[PullRequestStatus]) -> Option<Vec<RequestState>> {
    if states.is_empty() {
        return None;
    }
    let mut mapped: Vec<RequestState> = Vec::new();
    for state in states {
        let obs: &[RequestState] = match state {
            PullRequestStatus::Open => &[RequestState::New, RequestState::Review],
            PullRequestStatus::Merged => &[RequestState::Accepted],
            PullRequestStatus::Declined => &[RequestState::Declined],
            PullRequestStatus::Withdrawn => &[RequestState::Revoked],
            PullRequestStatus::Closed => &[RequestState::Declined],
            PullRequestStatus::Superseded => &[RequestState::Superseded],
            PullRequestStatus::Deleted => &[RequestState::Deleted],
        };
        for state in obs {
            if !mapped.contains(state) {
                mapped.push(*state);
            }
        }
    }
    Some(mapped)
}

/// The wire state a unified-state filter queries the Gitea arm
/// with: `Open` alone queries `open`, non-open states alone
/// query `closed`, a mix queries `all` and filters client-side.
/// An empty filter queries `open`, the Gitea arm's default.
fn gitea_state_for(states: &[PullRequestStatus]) -> GiteaPullRequestState {
    if states.is_empty() {
        return GiteaPullRequestState::Open;
    }
    let want_open = states.contains(&PullRequestStatus::Open);
    let want_closed = states.iter().any(|state| *state != PullRequestStatus::Open);
    match (want_open, want_closed) {
        (true, false) => GiteaPullRequestState::Open,
        (false, true) => GiteaPullRequestState::Closed,
        _ => GiteaPullRequestState::All,
    }
}

/// Whether a Gitea summary matches the search's exact states,
/// creator, and repo. The OBS arm needs no such filter: it
/// filters server-side.
fn matches_query(summary: &PullRequestSummary, query: &PullRequestSearch) -> bool {
    if !query.states.is_empty() && !query.states.contains(&summary.status) {
        return false;
    }
    if let Some(creator) = &query.creator {
        if summary.author != *creator {
            return false;
        }
    }
    if let Some((owner, repo)) = &query.repo {
        let in_repo = match &summary.reference {
            PullRequestRef::Gitea {
                owner: summary_owner,
                repo: summary_repo,
                ..
            } => summary_owner == owner && summary_repo == repo,
            _ => false,
        };
        if !in_repo {
            return false;
        }
    }
    true
}

/// The build-link comment body: the package page link first,
/// then one line per configured instance carrying that
/// instance's summary for `package` — the
/// repository/architecture cells with a status for the package,
/// `repository/arch: code`, or `no results for <package>` when
/// no cell carries one, or the read failure when the instance
/// could not be read. A cell marked dirty carries ` (dirty)` on
/// its code: its state may already be stale.
pub fn build_comment_body(
    project: &str,
    package: &str,
    link: &str,
    outcomes: &[InstanceBuildResults],
) -> String {
    let mut lines = vec![
        format!("Build results for {project}/{package}: {link}"),
        String::new(),
    ];
    for outcome in outcomes {
        let summary = match &outcome.outcome {
            Ok(results) => {
                let mut cells = Vec::new();
                for cell in &results.results {
                    for status in &cell.statuses {
                        if status.package == package {
                            let dirty = if cell.dirty { " (dirty)" } else { "" };
                            cells.push(format!(
                                "{}/{}: {}{dirty}",
                                cell.repository, cell.arch, status.code
                            ));
                        }
                    }
                }
                if cells.is_empty() {
                    format!("no results for {package}")
                } else {
                    cells.join(", ")
                }
            }
            Err(err) => format!("error: {err}"),
        };
        lines.push(format!(
            "instance: {} ({}): {summary}",
            outcome.alias, outcome.api_url
        ));
    }
    lines.join("\n")
}

// ---------- Filing targets ----------
// The filing-target builders behind `submit_from_checkout`:
// the OBS target and the Gitea target in two phases, from the
// backend-neutral filing and the checkout.

/// The OBS filing target from the filing: the foreign
/// (Gitea) flags are refused, the required flags are named, the
/// CVEs are parsed. The source is the checkout itself.
pub(crate) fn obs_submit_target(
    wc: &WorkingCopy,
    filing: &SubmitFiling,
) -> Result<SubmitTarget, GeectlError> {
    refuse_gitea_flags(filing)?;
    let target_project = filing.target_project.as_deref().ok_or_else(|| {
        GeectlError::new(
            ErrorKind::InvalidInput,
            "--target-project is required to file an OBS submit request",
        )
    })?;
    // The submission text has two spellings: the OBS
    // `--description`, or the shared `--title`/`--body` pair,
    // which composes it (the title as the headline, the body
    // after a blank line). One spelling, not both; a body
    // without a title is not a spelling at all.
    if filing.description.is_some() && (filing.title.is_some() || filing.body.is_some()) {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            "pass --description or --title/--body, not both: they are two spellings of the submission text",
        ));
    }
    let description = match filing.description.as_deref() {
        Some(description) => description.to_string(),
        None => {
            let title = filing.title.as_deref().ok_or_else(|| {
                GeectlError::new(
                    ErrorKind::InvalidInput,
                    "--description or --title is required to file an OBS submit request",
                )
            })?;
            if title.trim().is_empty() {
                return Err(GeectlError::new(
                    ErrorKind::InvalidInput,
                    "--title must not be blank: a whitespace-only title files a blank headline",
                ));
            }
            match filing.body.as_deref() {
                Some(body) => format!("{title}\n\n{body}"),
                None => title.to_string(),
            }
        }
    };
    let changes_entry = filing.changes_entry.as_deref().ok_or_else(|| {
        GeectlError::new(
            ErrorKind::InvalidInput,
            "--changes-entry is required to file an OBS submit request",
        )
    })?;
    let mut cves = Vec::new();
    for value in &filing.cve {
        cves.push(CveId::parse(value)?);
    }
    let mut payload = SrPayload::new(
        &wc.project,
        &wc.package,
        target_project,
        filing.target_package.as_deref().unwrap_or(&wc.package),
        &description,
        changes_entry,
        &cves,
    )?;
    if filing.without_cleanup {
        payload = payload.without_cleanup();
    }
    Ok(SubmitTarget::Obs(payload))
}

/// Refuse the Gitea arm's flags on an OBS-native checkout: each
/// names what applies instead, so the agent sees the OBS spelling.
fn refuse_gitea_flags(filing: &SubmitFiling) -> Result<(), GeectlError> {
    if filing.repo.is_some() {
        return Err(GeectlError::new(
            ErrorKind::UnsupportedFlagForBackend,
            "--repo does not apply to an OBS-native checkout: an OBS submit request targets a project, not a Gitea repo",
        ));
    }
    if filing.head.is_some() {
        return Err(GeectlError::new(
            ErrorKind::UnsupportedFlagForBackend,
            "--head does not apply to an OBS-native checkout: the request files the checkout as it stands",
        ));
    }
    if filing.base.is_some() {
        return Err(GeectlError::new(
            ErrorKind::UnsupportedFlagForBackend,
            "--base does not apply to an OBS-native checkout: the target is --target-project",
        ));
    }
    if filing.draft {
        return Err(GeectlError::new(
            ErrorKind::UnsupportedFlagForBackend,
            "--draft does not apply to an OBS-native checkout: OBS has no draft requests",
        ));
    }
    Ok(())
}

/// The parts of a Gitea filing target the checkout already
/// knows, before any API read: the target repo when the flags name
/// it (else the origin, for the parent resolution), the head, the
/// base when the flags or the checkout name it (else the target's
/// default branch), and the fork remote when the checkout has one.
/// Built before any credential
/// resolution, so an invalid flag fails as InvalidInput whether or
/// not credentials are configured.
#[derive(Debug)]
pub(crate) struct GitSubmitParts {
    /// The target repo when `--repo` names it; None when it must
    /// default to the origin's parent.
    pub(crate) repo: Option<(String, String)>,
    /// The origin repo, when it was read: always, for the head
    /// qualification in phase two — a bare head names a branch on
    /// the fork, and only the origin says which fork that is,
    /// except when the origin is the target repo itself, where
    /// the `fork` remote says so. None
    /// when `--repo` was explicit and the checkout carries no
    /// readable origin; the target verification re-reads the origin
    /// before anything files, so an unreadable origin is refused
    /// there, not silently filed bare.
    pub(crate) origin: Option<(String, String)>,
    /// The fork repo, when the checkout has a `fork` remote: the
    /// head lives on it when the origin is the target repo itself
    /// — a bare head names a branch on the fork, and only the fork
    /// says which fork that is. None when the checkout carries no
    /// `fork` remote; the target verification re-reads the fork
    /// before anything files, so an unreadable fork is refused
    /// there, not silently filed bare.
    pub(crate) fork: Option<(String, String)>,
    /// The branch the change comes from.
    pub(crate) head: String,
    /// The target branch when the flags or the checkout's scmsync
    /// branch name it; None when it must default to the target
    /// repo's default branch.
    pub(crate) base: Option<String>,
    /// The pull request title.
    pub(crate) title: String,
    /// The pull request body.
    pub(crate) body: Option<String>,
    /// Open the pull request as a draft.
    pub(crate) draft: bool,
}

/// The Gitea filing target from the filing, phase one: the
/// foreign (OBS) flags are refused, the required flags are named,
/// and what the checkout already knows is resolved — the repo from
/// `--repo` or the origin remote, the head from `--head` or the
/// current branch, the base from `--base` or the checkout's
/// scmsync branch, and the fork from the checkout's `fork` remote
/// when it has one. The origin is read whether or not `--repo`
/// names the target: the default path resolves the parent from
/// it, and the explicit path qualifies the head with it (phase
/// two). The `factory` base is refused here when it is already
/// known; a defaulted base is refused in phase two. A bare `--head`
/// is refused here too when there is no working copy to qualify it
/// from.
pub(crate) fn git_submit_parts(
    wc: Option<&WorkingCopy>,
    filing: &SubmitFiling,
    instance_url: &str,
) -> Result<GitSubmitParts, GeectlError> {
    refuse_obs_flags(filing)?;
    // The origin is read in both paths: the default path needs it
    // to resolve the parent, and the explicit path needs it to
    // qualify the head (phase two) — a bare head lives on the
    // fork, and only the origin names the fork. With an explicit
    // `--repo` the origin is best-effort: a checkout without a
    // readable origin still reaches the named target, and the
    // target verification re-reads the origin before anything
    // files, so an unreadable origin is refused there. Without a
    // working copy there is no origin to read: the flags name
    // everything, and the flags path verifies the head's fork
    // before anything files.
    let (repo, origin) = match &filing.repo {
        Some(repo) => (
            Some(parse_gitea_repo(repo)?),
            wc.and_then(|wc| origin_repo(wc, instance_url).ok()),
        ),
        None => {
            let wc = wc.ok_or_else(|| {
                GeectlError::new(
                    ErrorKind::InvalidInput,
                    "--repo is required to open a Gitea pull request without a working copy: pass --repo, --head and --base",
                )
            })?;
            let origin = origin_repo(wc, instance_url)?;
            (None, Some(origin))
        }
    };
    // The fork remote is read best-effort, like the origin under
    // an explicit `--repo`: it only matters when the origin is the
    // target repo itself — a pool checkout files its head from the
    // fork — and the target verification re-reads it before
    // anything files, so an unreadable fork is refused there.
    // Without a working copy there is no fork remote to read.
    let fork = wc.and_then(|wc| crate::working_copy::fork_repo(wc, instance_url).ok());
    let head = match &filing.head {
        Some(head) => head.clone(),
        None => match wc {
            Some(wc) => current_branch(wc)?,
            None => {
                return Err(GeectlError::new(
                    ErrorKind::InvalidInput,
                    "--head is required to open a Gitea pull request without a working copy: pass --repo, --head and --base",
                ));
            }
        },
    };
    // Without a working copy a bare head names nothing: the flags
    // path refuses it here, before any credential resolution — the
    // CLI validates the parts before resolving the token, so a live
    // filing with a bare head and no token reports the bare head,
    // not the missing token. With a working copy a bare head is the
    // current branch, qualified by the checkout — but an explicit
    // qualified head is checked the same way, so a malformed one
    // reports the shape before any network read instead of failing
    // later in phase two with the generic branch-name error.
    if wc.is_none() || head.contains(':') {
        split_flags_head(&head)?;
    }
    // Without a working copy there is no scmsync branch to
    // default from, and the target-default-branch default in phase
    // two is a network read, not pure validation — so the flags
    // path requires --base up front, like it requires --repo and
    // --head. With a working copy the scmsync branch still
    // defaults it, as before.
    let base = match &filing.base {
        Some(base) => Some(base.clone()),
        None => match wc {
            Some(wc) => wc.scmsync_branch.clone(),
            None => {
                return Err(GeectlError::new(
                    ErrorKind::InvalidInput,
                    "--base is required to open a Gitea pull request without a working copy: pass --repo, --head and --base",
                ));
            }
        },
    };
    if let Some(base) = &base {
        refuse_factory_base(base)?;
    }
    let title = filing.title.as_deref().ok_or_else(|| {
        GeectlError::new(
            ErrorKind::InvalidInput,
            "--title is required to open a Gitea pull request",
        )
    })?;
    // The flags path validates the head label and the base branch
    // here, before any credential resolution: `PrCreateOptions::new`
    // runs the same checks in phase two, after the token gate —
    // without this, a malformed head or base with no token configured
    // would report the missing token instead of the flag. With a
    // working copy the head may be bare (qualified in phase two) and
    // the base may come from the checkout, so this runs flags-only.
    // The check is the same one phase two runs, so it refuses
    // nothing phase two would accept — only earlier. The base is
    // Some here by construction (the missing --base refusal above
    // fires first); the if-let keeps it that way without an unwrap.
    if wc.is_none() {
        if let Some(base) = &base {
            let _ = PrCreateOptions::new(&head, base, title)?;
        }
    }
    Ok(GitSubmitParts {
        repo,
        origin,
        fork,
        head,
        base,
        title: title.to_string(),
        body: filing.body.clone(),
        draft: filing.draft,
    })
}

/// Refuse a pull request onto the `factory` branch: it does not
/// take pull requests. The Factory leg is an OBS submit request,
/// never a Gitea PR — the devel branch takes the PR instead. The
/// match is case-insensitive: the rule names the Factory leg, not
/// a case-sensitive branch spelling, so `Factory` is refused like
/// `factory`.
fn refuse_factory_base(base: &str) -> Result<(), GeectlError> {
    if base.eq_ignore_ascii_case("factory") {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            "the factory branch does not take pull requests: target the devel branch with --base instead, and file the Factory leg as an OBS submit request (`pull-request submit` or `request file`)",
        ));
    }
    Ok(())
}

/// Qualify a bare head with the fork owner: Gitea resolves a bare
/// head against the base repo, so a bare branch that also exists
/// on the target would file from the target's branch, and one
/// that does not fails head-not-found. A head the caller already
/// qualified (`owner:branch`) passes through untouched.
fn qualify_head(head: &str, owner: &str) -> String {
    if head.contains(':') {
        head.to_string()
    } else {
        format!("{owner}:{head}")
    }
}

/// Split an `owner:branch` head, refusing a bare `--head` with
/// no working copy to resolve it from, and refusing a malformed
/// one: exactly one `:`, non-empty owner and branch. A bare head
/// needs a working copy to qualify the fork owner, so the
/// flags-only path names `owner:branch` up front; a malformed head
/// reports the shape instead of reaching the fork/branch
/// verification, which would 404 on it. The flags path refuses it
/// in `git_submit_parts` too, before any credential resolution — a
/// live filing with a bare or malformed head and no token reports
/// the head, not the missing token.
pub(crate) fn split_flags_head(head: &str) -> Result<(&str, &str), GeectlError> {
    let (owner, branch) = head.split_once(':').ok_or_else(|| {
        GeectlError::new(
            ErrorKind::InvalidInput,
            "a bare --head needs a working copy to resolve the fork owner: pass --head as owner:branch",
        )
    })?;
    if owner.is_empty() || branch.is_empty() || branch.contains(':') {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            format!(
                "invalid --head {head:?}: expected owner:branch (exactly one ':', non-empty owner and branch)"
            ),
        ));
    }
    Ok((owner, branch))
}

/// The Gitea filing target from the filing, phase two: the
/// repo defaults to the origin's parent (resolved via `repo_get`
/// on the origin) and the base to the target repo's default branch
/// (via `repo_get`, only when the checkout carries no scmsync
/// branch). The head is qualified with the origin owner
/// (`owner:branch`) whenever the target is not the origin repo;
/// when the origin is the target repo itself, the head qualifies
/// with the checkout's `fork` remote owner instead (bare when
/// there is no fork remote): Gitea resolves a bare head against
/// the base repo, so a bare
/// branch that also exists on the target would file from the
/// target's branch — or fail head-not-found when it does not. A
/// parentless origin is not a fork and names no target; a default
/// branch of `factory` is refused like an explicit one.
pub(crate) fn resolve_git_submit_target(
    parts: GitSubmitParts,
    gitea: &GiteaClient,
) -> Result<SubmitTarget, GeectlError> {
    // Destructured up front: the target resolution moves `repo`,
    // `origin` and `base` out of the parts in turn, and the head
    // qualification below still needs the origin and the head.
    let GitSubmitParts {
        repo,
        origin,
        fork,
        head,
        base,
        title,
        body,
        draft,
    } = parts;
    let (owner, repo) = match repo {
        Some(repo) => repo,
        None => {
            // Unreachable by construction — `git_submit_parts`
            // sets exactly one of `repo`/`origin` — but kept as a
            // defensive error rather than an unwrap: a parts value
            // built any other way must not panic here.
            let (origin_owner, origin_repo) = origin.as_ref().ok_or_else(|| {
                GeectlError::new(
                    ErrorKind::InternalError,
                    "the submit target has no repo and no origin to resolve it from",
                )
            })?;
            let origin = gitea.repo_get(origin_owner, origin_repo)?;
            let parent = origin.parent.as_ref().ok_or_else(|| {
                GeectlError::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "the checkout's origin {origin_owner}/{origin_repo} is not a fork on this instance: pass --repo to name the repo the pull request goes to"
                    ),
                )
            })?;
            (parent.owner.login.clone(), parent.name.clone())
        }
    };
    let base = match base {
        Some(base) => base,
        None => {
            let target = gitea.repo_get(&owner, &repo)?;
            refuse_factory_base(&target.default_branch)?;
            target.default_branch
        }
    };
    // The head lives on the fork: qualify it with the origin
    // owner whenever the target is not the origin repo. When the
    // origin is the target repo itself, the head lives on the
    // checkout's `fork` remote instead, so it qualifies with the
    // fork owner; without a fork remote there is no owner to
    // qualify with and the head stays bare. Without a readable
    // origin there is no fork owner to qualify with either. The
    // target verification re-reads the origin and the fork before
    // anything files, so a bare head in those cases never files
    // unqualified.
    let head = match &origin {
        Some((origin_owner, origin_repo))
            if !(origin_owner.eq_ignore_ascii_case(&owner)
                && origin_repo.eq_ignore_ascii_case(&repo)) =>
        {
            qualify_head(&head, origin_owner)
        }
        Some(_) => match &fork {
            Some((fork_owner, _)) => qualify_head(&head, fork_owner),
            None => head,
        },
        None => head,
    };
    let mut options = PrCreateOptions::new(&head, &base, &title)?;
    options.body = body;
    options.draft = draft;
    Ok(SubmitTarget::Gitea {
        owner,
        repo,
        options,
    })
}

/// Refuse the OBS arm's flags on a git-backed checkout: each names
/// what applies instead, so the agent sees the Gitea spelling.
fn refuse_obs_flags(filing: &SubmitFiling) -> Result<(), GeectlError> {
    if filing.target_project.is_some() {
        return Err(GeectlError::new(
            ErrorKind::UnsupportedFlagForBackend,
            "--target-project does not apply to a git-backed checkout: the pull request goes to --repo",
        ));
    }
    if filing.target_package.is_some() {
        return Err(GeectlError::new(
            ErrorKind::UnsupportedFlagForBackend,
            "--target-package does not apply to a git-backed checkout: the pull request files the whole branch",
        ));
    }
    if filing.description.is_some() {
        return Err(GeectlError::new(
            ErrorKind::UnsupportedFlagForBackend,
            "--description does not apply to a git-backed checkout: the pull request takes --title and --body",
        ));
    }
    if filing.changes_entry.is_some() {
        return Err(GeectlError::new(
            ErrorKind::UnsupportedFlagForBackend,
            "--changes-entry does not apply to a git-backed checkout: OBS-only",
        ));
    }
    if !filing.cve.is_empty() {
        return Err(GeectlError::new(
            ErrorKind::UnsupportedFlagForBackend,
            "--cve does not apply to a git-backed checkout: OBS-only",
        ));
    }
    if filing.without_cleanup {
        return Err(GeectlError::new(
            ErrorKind::UnsupportedFlagForBackend,
            "--without-cleanup does not apply to a git-backed checkout: OBS-only",
        ));
    }
    if !filing.allow_missing_factory_deps.is_empty() {
        return Err(GeectlError::new(
            ErrorKind::UnsupportedFlagForBackend,
            "--allow-missing-factory-dep does not apply to a git-backed checkout: OBS-only",
        ));
    }
    Ok(())
}

/// The missing-OBS-arm error: the read needs OBS credentials.
fn missing_obs_arm() -> GeectlError {
    GeectlError::new(
        ErrorKind::ConfigError,
        format!("cannot read an OBS pull request without OBS credentials {OBS_CREDENTIALS_HINT}"),
    )
}

/// The missing-Gitea-arm error: the read needs a Gitea token.
fn missing_gitea_arm() -> GeectlError {
    GeectlError::new(
        ErrorKind::ConfigError,
        "cannot read a Gitea pull request without a Gitea token (GEECTL_GITEA_TOKEN or GEECTL_GITEA_TOKEN_FILE)",
    )
}

/// Find the head owner's fork of the target under a renamed name:
/// list the owner's repos and take the one whose parent is the
/// target. None when the owner holds no fork of the target — the
/// caller refuses with the fork-first remedy. The list runs after
/// an authenticated 404 on the derived name, or after a redirect
/// from it: a renamed repo 301s to its new name, and an anonymous
/// redirect reaches the list too — the list returns only public
/// repos for an anonymous caller, so nothing private leaks; worst
/// case is the fork-first remedy instead of the token error when
/// the server redirects a private renamed fork before checking
/// visibility.
fn renamed_fork_of(
    gitea: &GiteaClient,
    head_owner: &str,
    expected: &str,
) -> Result<Option<GiteaRepository>, GeectlError> {
    // A 404 from the list means the owner holds no visible repos —
    // a typo'd owner, or an owner with no repos at all — which is
    // the same as holding no fork of the target: None, so the caller
    // refuses with the fork-first remedy instead of leaking the raw
    // 404. Any other list failure propagates.
    let repos = match gitea.repo_list(Some(head_owner), None) {
        Ok(repos) => repos,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    Ok(repos.into_iter().find(|repo| {
        repo.parent
            .as_ref()
            .is_some_and(|parent| parent.full_name.eq_ignore_ascii_case(expected))
    }))
}

/// Verify a flags-only Gitea filing before anything files: the
/// head's fork is a fork of the target, the head branch exists on
/// the fork, and the base exists on the target. The head names the
/// fork (`owner:branch` files from `owner/<repo>`), so the fork
/// check reads the fork the head names instead of the checkout's
/// origin or `fork` remote — a head from a repo that is not a fork
/// of the target, or from the target itself, is refused with the
/// fork-first remedy, like the checkout path refuses a non-fork
/// origin. A fork renamed after forking no longer lives under the
/// derived name, and `owner:branch` carries no repo name — so a 404
/// on the derived name, or a redirect from it (Gitea 301s a renamed
/// repo to its new name), lists the head owner's repos for a fork of
/// the target, and the fork is read under its actual name; only when
/// the owner holds no fork of the target is the filing refused with
/// the fork-first remedy. The head check mirrors the checkout path's refusal of
/// an unpushed head: a head branch the fork does not carry is
/// refused naming it, so a typo'd or unpushed head fails before
/// the POST create. The base check mirrors the checkout path's: a
/// base the target does not carry is refused naming it. The token
/// error for a verification read that 404s without a token: an
/// anonymous read 404s for a private repository too, so the 404
/// cannot say the repo or branch does not exist — only that the
/// check needs a token.
fn verify_flags_submit_target(
    gitea: &GiteaClient,
    owner: &str,
    repo: &str,
    head_owner: &str,
    head_branch: &str,
    base: &str,
) -> Result<(), GeectlError> {
    let expected = format!("{owner}/{repo}");
    // The head repo under the derived name — or, when the fork was
    // renamed after forking, under its actual name: owner:branch
    // carries no repo name, so a 404 on the derived name lists the
    // head owner's repos for a fork of the target instead of
    // refusing outright. A redirect means the same thing — Gitea
    // 301s a renamed repo to its new name, and the client refuses
    // redirects as errors — so it lists too. Only when the owner
    // holds no fork of the target is the filing refused with the
    // fork-first remedy.
    let fork = match gitea.repo_get(head_owner, repo) {
        Ok(fork) => fork,
        Err(err) if err.kind() == ErrorKind::NotFound && !gitea.has_auth() => {
            return Err(unverifiable_without_token());
        }
        Err(err) if err.kind() == ErrorKind::NotFound || err.kind() == ErrorKind::Redirect => {
            match renamed_fork_of(gitea, head_owner, &expected)? {
                Some(fork) => fork,
                None => {
                    return Err(GeectlError::new(
                        ErrorKind::InvalidInput,
                        format!(
                            "the head repo {head_owner}/{repo} does not exist on this instance: fork {expected} first, then submit from the fork"
                        ),
                    ));
                }
            }
        }
        Err(err) => return Err(err),
    };
    // The fork's actual name: the derived name when the fork kept
    // it, the renamed name when it did not. The branch checks and
    // the error messages below name the fork as it exists, never
    // the derived name.
    let fork_name = fork.name.clone();
    let parent = fork.parent.as_ref().ok_or_else(|| {
        GeectlError::new(
            ErrorKind::InvalidInput,
            format!(
                "the head repo {head_owner}/{fork_name} is not a fork on this instance: it has no parent to file into — push the head to a fork of {expected} first"
            ),
        )
    })?;
    if !parent.full_name.eq_ignore_ascii_case(&expected) {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            format!(
                "refusing to file into {expected}: it is not the parent of the head repo {head_owner}/{fork_name} — a pull request goes to the parent repo, never the fork"
            ),
        ));
    }
    match gitea.branch_get(head_owner, &fork_name, head_branch) {
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound && !gitea.has_auth() => {
            return Err(unverifiable_without_token());
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(GeectlError::new(
                ErrorKind::InvalidInput,
                format!(
                    "the head branch {head_branch} does not exist on {head_owner}/{fork_name}: push the head to the fork first"
                ),
            ));
        }
        Err(err) => return Err(err),
    }
    match gitea.branch_get(owner, repo, base) {
        Ok(_) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound && !gitea.has_auth() => {
            Err(unverifiable_without_token())
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Err(GeectlError::new(
            ErrorKind::InvalidInput,
            format!(
                "the base branch {base} does not exist on {expected}: pass --base with a branch that exists on the target"
            ),
        )),
        Err(err) => Err(err),
    }
}

/// Verify the base of a Gitea maintenance submission before
/// filing: the base must be a branch the target repo carries — a
/// maintenance pull request targets a maintained branch, and a
/// bare create to any `--base` would file against a branch that
/// does not exist. A missing base is `InvalidInput`: the remedy
/// is a `--base` the target actually carries. The token error for
/// a verification read that 404s without a token: an anonymous
/// read 404s for a private repository too, so the 404 cannot say
/// the base does not exist — only that the check needs a token.
fn verify_maintenance_base(
    gitea: &GiteaClient,
    owner: &str,
    repo: &str,
    base: &str,
) -> Result<(), GeectlError> {
    match gitea.branch_get(owner, repo, base) {
        Ok(_) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound && !gitea.has_auth() => {
            Err(GeectlError::new(
                ErrorKind::ConfigError,
                "cannot verify the maintenance base without a Gitea token (GEECTL_GITEA_TOKEN or GEECTL_GITEA_TOKEN_FILE): an anonymous read 404s for a private repository too",
            ))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Err(GeectlError::new(
            ErrorKind::InvalidInput,
            format!(
                "the base branch {base} does not exist on {owner}/{repo}: pass --base with a branch that exists on the target"
            ),
        )),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::Credentials;
    use crate::http::{HttpClient, Timeout, UreqClient};
    use crate::obs::request::CleanupStep;
    use crate::obs::test_support::{basic_credentials, with_filing_spec_versions, FakeHttp};
    use crate::obs::{BuildResult, BuildResults, PackageBuildStatus};

    fn endpoint(repository: &str) -> PullRequestEndpoint {
        PullRequestEndpoint {
            repository: repository.to_string(),
            branch: None,
            commit: None,
        }
    }

    #[test]
    fn handle_obs_round_trips() {
        let parsed: PullRequestRef = "obs:1398977".parse().unwrap();
        assert_eq!(parsed, PullRequestRef::Obs(1398977));
        assert_eq!(parsed.to_string(), "obs:1398977");
    }

    #[test]
    fn handle_gitea_round_trips() {
        let parsed: PullRequestRef = "gitea:openSUSE/geectl#122".parse().unwrap();
        assert_eq!(
            parsed,
            PullRequestRef::Gitea {
                owner: "openSUSE".to_string(),
                repo: "geectl".to_string(),
                number: 122,
            }
        );
        assert_eq!(parsed.to_string(), "gitea:openSUSE/geectl#122");
    }

    #[test]
    fn handle_obs_id_is_canonical() {
        let parsed: PullRequestRef = "obs:007".parse().unwrap();
        assert_eq!(parsed, PullRequestRef::Obs(7));
        assert_eq!(parsed.to_string(), "obs:7");
    }

    #[test]
    fn handle_rejects_malformed() {
        for input in [
            "",
            "123",
            "obs:",
            "obs:0",
            "obs:-1",
            "obs:12x",
            "obs: 1",
            "OBS:1",
            "gitea:owner/repo",
            "gitea:owner/repo#",
            "gitea:owner/repo#0",
            "gitea:owner/repo#x",
            "gitea:owner#1",
            "gitea:/repo#1",
            "gitea:owner/#1",
            "gitea:a/b/c#1",
            "gitea:owner/repo#1#2",
            "gitea:own er/repo#1",
            "gitea:owner/repo #1",
            "github:owner/repo#1",
        ] {
            assert!(
                input.parse::<PullRequestRef>().is_err(),
                "{input:?} must not parse"
            );
        }
    }

    #[test]
    fn status_maps_every_obs_state() {
        assert_eq!(
            PullRequestStatus::from(RequestState::New),
            PullRequestStatus::Open
        );
        assert_eq!(
            PullRequestStatus::from(RequestState::Review),
            PullRequestStatus::Open
        );
        assert_eq!(
            PullRequestStatus::from(RequestState::Accepted),
            PullRequestStatus::Merged
        );
        assert_eq!(
            PullRequestStatus::from(RequestState::Declined),
            PullRequestStatus::Declined
        );
        assert_eq!(
            PullRequestStatus::from(RequestState::Revoked),
            PullRequestStatus::Withdrawn
        );
        assert_eq!(
            PullRequestStatus::from(RequestState::Superseded),
            PullRequestStatus::Superseded
        );
        assert_eq!(
            PullRequestStatus::from(RequestState::Deleted),
            PullRequestStatus::Deleted
        );
    }

    #[test]
    fn status_maps_gitea_states() {
        assert_eq!(
            PullRequestStatus::from_gitea("open", false).unwrap(),
            PullRequestStatus::Open
        );
        assert_eq!(
            PullRequestStatus::from_gitea("open", true).unwrap(),
            PullRequestStatus::Open
        );
        assert_eq!(
            PullRequestStatus::from_gitea("closed", true).unwrap(),
            PullRequestStatus::Merged
        );
        assert_eq!(
            PullRequestStatus::from_gitea("closed", false).unwrap(),
            PullRequestStatus::Closed
        );
        let err =
            PullRequestStatus::from_gitea("draft", false).expect_err("an unknown wire state fails");
        assert_eq!(err.kind(), ErrorKind::ServerError);
    }

    #[test]
    fn status_spellings_match_json() {
        for status in [
            PullRequestStatus::Open,
            PullRequestStatus::Merged,
            PullRequestStatus::Declined,
            PullRequestStatus::Withdrawn,
            PullRequestStatus::Closed,
            PullRequestStatus::Superseded,
            PullRequestStatus::Deleted,
        ] {
            assert_eq!(
                serde_json::to_string(&status).unwrap(),
                format!("\"{}\"", status.as_str()),
                "{status:?} serde spelling must match as_str",
            );
        }
        for state in [
            OpinionState::Asked,
            OpinionState::Approved,
            OpinionState::ChangesRequested,
            OpinionState::Commented,
            OpinionState::Dismissed,
            OpinionState::Superseded,
            OpinionState::Obsolete,
        ] {
            assert_eq!(
                serde_json::to_string(&state).unwrap(),
                format!("\"{}\"", state.as_str()),
                "{state:?} serde spelling must match as_str",
            );
        }
    }

    #[test]
    fn opinion_maps_every_obs_review_state() {
        assert_eq!(OpinionState::from(ReviewState::New), OpinionState::Asked);
        assert_eq!(
            OpinionState::from(ReviewState::Accepted),
            OpinionState::Approved
        );
        assert_eq!(
            OpinionState::from(ReviewState::Declined),
            OpinionState::ChangesRequested
        );
        assert_eq!(
            OpinionState::from(ReviewState::Superseded),
            OpinionState::Superseded
        );
        assert_eq!(
            OpinionState::from(ReviewState::Obsoleted),
            OpinionState::Obsolete
        );
    }

    #[test]
    fn opinion_maps_gitea_states() {
        assert_eq!(
            OpinionState::from_gitea("PENDING", false).unwrap(),
            OpinionState::Asked
        );
        assert_eq!(
            OpinionState::from_gitea("REQUEST_REVIEW", false).unwrap(),
            OpinionState::Asked
        );
        assert_eq!(
            OpinionState::from_gitea("APPROVED", false).unwrap(),
            OpinionState::Approved
        );
        assert_eq!(
            OpinionState::from_gitea("REQUEST_CHANGES", false).unwrap(),
            OpinionState::ChangesRequested
        );
        assert_eq!(
            OpinionState::from_gitea("COMMENT", false).unwrap(),
            OpinionState::Commented
        );
        assert_eq!(
            OpinionState::from_gitea("APPROVED", true).unwrap(),
            OpinionState::Dismissed
        );
        let err =
            OpinionState::from_gitea("UNKNOWN", false).expect_err("an unknown wire state fails");
        assert_eq!(err.kind(), ErrorKind::ServerError);
    }

    #[test]
    fn gitea_team_review_carries_the_team_id() {
        let reviews: Vec<GiteaReview> =
            serde_json::from_str(&pending_reviews_json()).expect("fixture reviews parse");
        let team = opinion_from_gitea_review(&reviews[1]).unwrap();
        assert_eq!(team.reviewer, "@probe-team");
        assert_eq!(team.team_id, Some(3));
        assert_eq!(team.group, None);
        assert_eq!(team.state, OpinionState::Asked);
        let user = opinion_from_gitea_review(&reviews[0]).unwrap();
        assert_eq!(user.reviewer, "bob");
        assert_eq!(user.team_id, None);
        assert_eq!(user.group, None);
    }

    #[test]
    fn pending_review_requests_carry_team_ids() {
        let reviews: Vec<GiteaReview> =
            serde_json::from_str(&pending_reviews_json()).expect("fixture reviews parse");
        let (users, teams) = pending_review_requests(&reviews);
        assert_eq!(users, vec!["bob".to_string()]);
        assert_eq!(
            teams,
            vec![PendingTeam {
                id: 3,
                name: "probe-team".to_string(),
            }]
        );
    }

    #[test]
    fn pull_request_json_carries_the_text_handle_and_all_keys() {
        let pull_request = PullRequest {
            reference: PullRequestRef::Obs(1398977),
            title: "Patterns".to_string(),
            description: String::new(),
            author: "scarabeusiv".to_string(),
            status: PullRequestStatus::Open,
            draft: false,
            merged: false,
            mergeable: None,
            merge_base: None,
            source: endpoint("home:scarabeus_iv:patterns/patterns-base"),
            target: endpoint("openSUSE:Factory/patterns-base"),
            action_count: 1,
            reviews: vec![ReviewOpinion {
                reviewer: "dimstar".to_string(),
                team_id: None,
                group: None,
                state: OpinionState::Approved,
                comment: String::new(),
                when: None,
            }],
            labels: vec![],
        };
        let json = serde_json::to_value(&pull_request).unwrap();
        assert_eq!(json["reference"], "obs:1398977");
        assert_eq!(json["status"], "open");
        assert_eq!(json["title"], "Patterns");
        assert_eq!(json["author"], "scarabeusiv");
        assert_eq!(json["draft"], false);
        assert_eq!(json["merged"], false);
        assert_eq!(json["mergeable"], serde_json::Value::Null);
        assert_eq!(json["merge_base"], serde_json::Value::Null);
        assert_eq!(json["reviews"][0]["state"], "approved");
        assert_eq!(json["reviews"][0]["team_id"], serde_json::Value::Null);
        assert_eq!(json["reviews"][0]["group"], serde_json::Value::Null);
        assert_eq!(json["action_count"], 1);
        assert_eq!(json["labels"], serde_json::json!([]));
        let round_tripped: PullRequest = serde_json::from_value(json).unwrap();
        assert_eq!(round_tripped, pull_request);
    }

    #[test]
    fn pull_request_summary_json_round_trips() {
        let summary = PullRequestSummary {
            reference: PullRequestRef::Gitea {
                owner: "openSUSE".to_string(),
                repo: "geectl".to_string(),
                number: 122,
            },
            title: "change_review_state".to_string(),
            author: "scarabeusiv".to_string(),
            status: PullRequestStatus::Open,
            source: endpoint("scarabeusiv/geectl"),
            target: endpoint("openSUSE/geectl"),
            action_count: 1,
        };
        let json = serde_json::to_string(&summary).unwrap();
        assert!(json.contains("\"gitea:openSUSE/geectl#122\""));
        let round_tripped: PullRequestSummary = serde_json::from_str(&json).unwrap();
        assert_eq!(round_tripped, summary);
    }

    #[test]
    fn client_builds_from_both_backend_clients() {
        let http = UreqClient::new(Timeout::default()).unwrap();
        let obs = ObsClient::new(&http);
        let gitea = GiteaClient::new(
            &http,
            Credentials::Bearer {
                token: "test-token".to_string(),
            },
        )
        .unwrap();
        let client = PullRequestClient::new(Some(&obs), Some(&gitea));
        assert!(client.obs().is_some());
        assert!(client.gitea().is_some());
        let _neither = PullRequestClient::new(None, None);
    }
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

    const DELETE_REQUEST_XML: &str = r#"<request creator="creator" id="124">
  <action type="delete">
    <target project="home:foo" package="bar" />
  </action>
  <state name="declined" when="2010-12-27T01:36:29" who="abc" />
</request>"#;

    const INCIDENT_REQUEST_XML: &str = r#"<request creator="adrianSuSE" id="107538">
  <action type="maintenance_incident">
    <source project="home:adrianSuSE:branches:OBS_Maintained:build" />
    <target project="openSUSE:Maintenance" />
    <options>
      <sourceupdate>cleanup</sourceupdate>
    </options>
  </action>
  <state name="superseded" when="2016-04-15T06:32:27" who="adrianSuSE" />
</request>"#;

    const RELEASE_REQUEST_XML: &str = r#"<request creator="alice" id="107539">
  <action type="release">
    <source project="home:alice" />
    <target project="openSUSE:Maintenance" />
  </action>
  <state name="superseded" when="2016-04-15T06:32:27" who="alice" />
</request>"#;

    const MAINTENANCE_RELEASE_REQUEST_XML: &str = r#"<request creator="alice" id="107540">
  <action type="maintenance_release">
    <source project="home:alice" />
    <target project="openSUSE:Maintenance" />
  </action>
  <state name="superseded" when="2016-04-15T06:32:27" who="alice" />
</request>"#;

    /// A pull-request JSON body, shaped like Gitea 1.24.7 answers.
    const PR_JSON: &str = r#"{"number": 122, "user": {"login": "scarabeusiv"}, "title": "change_review_state", "body": "A test PR body.", "labels": [{"name": "bug"}], "state": "open", "draft": false, "merged": false, "mergeable": true, "head": {"label": "scarabeusiv:change-review-state", "ref": "change-review-state", "sha": "e490820bfabf010f5f267335067a52757aca72af2f62b02e38dad0d43a50f7aa", "repo": {"full_name": "scarabeusiv/geectl"}}, "base": {"label": "main", "ref": "main", "sha": "e490820bfabf010f5f267335067a52757aca72af2f62b02e38dad0d43a50f7aa", "repo": {"full_name": "openSUSE/geectl"}}}"#;

    /// Two reviews, shaped like Gitea 1.24.7 answers.
    const REVIEWS_JSON: &str = r#"[{"user": {"login": "plusky"}, "state": "APPROVED", "body": "Looks good.", "dismissed": false, "submitted_at": "2026-11-22T19:52:58Z"}, {"user": {"login": "mimi1vx"}, "state": "COMMENT", "body": "One nit.", "dismissed": false, "submitted_at": "2026-11-22T19:53:10Z"}]"#;

    /// An issue-search item, shaped like Gitea 1.24.7 answers.
    fn issue_json(number: u64, state: &str, merged: bool, author: &str) -> String {
        issue_json_in(number, state, merged, author, "openSUSE/geectl")
    }

    /// An issue-search item in the named repo.
    fn issue_json_in(number: u64, state: &str, merged: bool, author: &str, repo: &str) -> String {
        format!(
            r#"{{"number": {number}, "user": {{"login": "{author}"}}, "title": "change_review_state", "body": "A test PR body.", "labels": [], "state": "{state}", "pull_request": {{"merged": {merged}, "draft": false}}, "repository": {{"full_name": "{repo}"}}}}"#
        )
    }

    fn obs_client<'a>(http: &'a dyn HttpClient) -> ObsClient<'a> {
        ObsClient::with_credentials(http, basic_credentials()).unwrap()
    }

    fn gitea_client<'a>(http: &'a dyn HttpClient) -> GiteaClient<'a> {
        GiteaClient::new(
            http,
            Credentials::Bearer {
                token: "test-token".to_string(),
            },
        )
        .unwrap()
    }

    #[test]
    fn show_obs_reads_the_request() {
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/request/123?withhistory=1",
            REQUEST_XML,
        );
        let obs = obs_client(&http);
        let client = PullRequestClient::new(Some(&obs), None);
        let pr = client.show(&PullRequestRef::Obs(123)).unwrap();
        assert_eq!(pr.reference, PullRequestRef::Obs(123));
        assert_eq!(pr.title, "");
        assert_eq!(pr.author, "creator");
        assert_eq!(pr.status, PullRequestStatus::Open);
        assert!(!pr.draft);
        assert!(!pr.merged);
        assert_eq!(pr.mergeable, None);
        // The first action is the submit: source xyz/abc, no
        // revision pinned, no target named.
        assert_eq!(pr.source.repository, "xyz/abc");
        assert_eq!(pr.source.commit, None);
        assert_eq!(pr.target.repository, "");
        assert_eq!(pr.reviews.len(), 1);
        assert_eq!(pr.reviews[0].reviewer, "group group1");
        assert_eq!(pr.reviews[0].group.as_deref(), Some("group1"));
        assert_eq!(pr.reviews[0].team_id, None);
        assert_eq!(pr.reviews[0].state, OpinionState::Asked);
        assert_eq!(pr.reviews[0].comment, "review start");
        assert_eq!(pr.reviews[0].when.as_deref(), Some("2010-12-28T00:11:22"));
        assert!(pr.labels.is_empty());
    }

    #[test]
    fn show_obs_delete_reads_the_target() {
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/request/124?withhistory=1",
            DELETE_REQUEST_XML,
        );
        let obs = obs_client(&http);
        let client = PullRequestClient::new(Some(&obs), None);
        let pr = client.show(&PullRequestRef::Obs(124)).unwrap();
        assert_eq!(pr.status, PullRequestStatus::Declined);
        assert_eq!(pr.source.repository, "");
        assert_eq!(pr.target.repository, "home:foo/bar");
    }

    #[test]
    fn show_gitea_reads_the_pr_and_its_reviews() {
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                PR_JSON,
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                REVIEWS_JSON,
            );
        let gitea = gitea_client(&http);
        let client = PullRequestClient::new(None, Some(&gitea));
        let reference = PullRequestRef::Gitea {
            owner: "openSUSE".to_string(),
            repo: "geectl".to_string(),
            number: 122,
        };
        let pr = client.show(&reference).unwrap();
        assert_eq!(pr.reference, reference);
        assert_eq!(pr.title, "change_review_state");
        assert_eq!(pr.description, "A test PR body.");
        assert_eq!(pr.author, "scarabeusiv");
        assert_eq!(pr.status, PullRequestStatus::Open);
        assert_eq!(pr.mergeable, Some(true));
        assert!(pr.merge_base.is_none());
        assert_eq!(pr.source.repository, "scarabeusiv/geectl");
        assert_eq!(pr.source.branch.as_deref(), Some("change-review-state"));
        assert_eq!(pr.target.repository, "openSUSE/geectl");
        assert_eq!(pr.target.branch.as_deref(), Some("main"));
        assert_eq!(pr.labels, vec!["bug"]);
        assert_eq!(pr.reviews.len(), 2);
        assert_eq!(pr.reviews[0].reviewer, "plusky");
        assert_eq!(pr.reviews[0].state, OpinionState::Approved);
        assert_eq!(pr.reviews[0].comment, "Looks good.");
        assert_eq!(pr.reviews[1].state, OpinionState::Commented);
    }

    #[test]
    fn show_gitea_carries_the_merge_base() {
        // The wire `merge_base` is the merge base of the head and
        // base commits: the old side of a pull-request comparison
        // is addressed at it, never at the base tip, which moves.
        // The fixture mirrors the packaging skill's mock PR, which
        // serves `merge_base` as a top-level SHA.
        let pr_json = PR_JSON.replace(
            "\"mergeable\": true",
            "\"mergeable\": true, \"merge_base\": \"0123456789abcdef0123456789abcdef01234567\"",
        );
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                &pr_json,
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                REVIEWS_JSON,
            );
        let gitea = gitea_client(&http);
        let client = PullRequestClient::new(None, Some(&gitea));
        let reference = PullRequestRef::Gitea {
            owner: "openSUSE".to_string(),
            repo: "geectl".to_string(),
            number: 122,
        };
        let pr = client.show(&reference).unwrap();
        assert_eq!(
            pr.merge_base.as_deref(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
    }

    #[test]
    fn show_gitea_empty_merge_base_reads_as_none() {
        // An empty wire `merge_base` normalizes to None on ingest:
        // it renders no line and serializes as null, never "".
        let pr_json = PR_JSON.replace(
            "\"mergeable\": true",
            "\"mergeable\": true, \"merge_base\": \"\"",
        );
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                &pr_json,
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                REVIEWS_JSON,
            );
        let gitea = gitea_client(&http);
        let client = PullRequestClient::new(None, Some(&gitea));
        let reference = PullRequestRef::Gitea {
            owner: "openSUSE".to_string(),
            repo: "geectl".to_string(),
            number: 122,
        };
        let pr = client.show(&reference).unwrap();
        assert!(pr.merge_base.is_none());
    }

    #[test]
    fn show_gitea_fails_when_reviews_fail() {
        // The reviews are part of the read, not enrichment: when
        // their fetch fails the whole read fails, so a returned PR
        // never silently carries no reviews.
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                PR_JSON,
            )
            .with_get_error(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                ErrorKind::NetworkError,
            );
        let gitea = gitea_client(&http);
        let client = PullRequestClient::new(None, Some(&gitea));
        let reference = PullRequestRef::Gitea {
            owner: "openSUSE".to_string(),
            repo: "geectl".to_string(),
            number: 122,
        };
        let err = client
            .show(&reference)
            .expect_err("a failed reviews fetch must fail the read");
        assert_eq!(err.kind(), ErrorKind::NetworkError);
        // The PR read ran first: the failure is on the reviews
        // fetch, not on the PR itself.
        assert!(http.get_calls().iter().any(
            |(url, _)| url == "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122"
        ));
    }

    #[test]
    fn show_missing_arm_fails_closed() {
        let http = FakeHttp::new();
        let obs = obs_client(&http);
        let gitea = gitea_client(&http);
        let err = PullRequestClient::new(None, None)
            .show(&PullRequestRef::Obs(1))
            .expect_err("an OBS read without an OBS arm must fail");
        assert_eq!(err.kind(), ErrorKind::ConfigError);
        let reference = PullRequestRef::Gitea {
            owner: "openSUSE".to_string(),
            repo: "geectl".to_string(),
            number: 122,
        };
        let err = PullRequestClient::new(Some(&obs), None)
            .show(&reference)
            .expect_err("a Gitea read without a Gitea arm must fail");
        assert_eq!(err.kind(), ErrorKind::ConfigError);
        let err = PullRequestClient::new(None, Some(&gitea))
            .show(&PullRequestRef::Obs(1))
            .expect_err("an OBS read without an OBS arm must fail");
        assert_eq!(err.kind(), ErrorKind::ConfigError);
    }

    #[test]
    fn search_obs_defaults_to_the_open_states() {
        let collection = format!("<collection matches=\"1\">\n{REQUEST_XML}\n</collection>");
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/search/request?match=state%5B%40name%3D%27new%27%20or%20%40name%3D%27review%27%20or%20%40name%3D%27declined%27%5D",
            &collection,
        );
        let obs = obs_client(&http);
        let client = PullRequestClient::new(Some(&obs), None);
        let query = PullRequestSearch {
            backend: Some(PullRequestBackend::Obs),
            ..Default::default()
        };
        let summaries = client.search(&query).unwrap().summaries;
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].reference, PullRequestRef::Obs(123));
        assert_eq!(summaries[0].status, PullRequestStatus::Open);
        assert_eq!(summaries[0].source.repository, "xyz/abc");
    }

    #[test]
    fn search_obs_pages_past_the_result_limit() {
        // The default OBS search is too broad for the server's
        // configured result limit, so the arm pages: the first
        // round trip is refused, then one 1000-row page carries
        // the single match.
        let collection = format!("<collection matches=\"1\">\n{REQUEST_XML}\n</collection>");
        let http = FakeHttp::new()
            .with_get_error(
                "https://api.opensuse.org/search/request?match=state%5B%40name%3D%27new%27%20or%20%40name%3D%27review%27%20or%20%40name%3D%27declined%27%5D",
                ErrorKind::ResultLimitExceeded,
            )
            .with_get(
                "https://api.opensuse.org/search/request?match=state%5B%40name%3D%27new%27%20or%20%40name%3D%27review%27%20or%20%40name%3D%27declined%27%5D&limit=1000&offset=0",
                &collection,
            );
        let obs = obs_client(&http);
        let client = PullRequestClient::new(Some(&obs), None);
        let query = PullRequestSearch {
            backend: Some(PullRequestBackend::Obs),
            ..Default::default()
        };
        let summaries = client.search(&query).unwrap().summaries;
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].reference, PullRequestRef::Obs(123));
    }

    #[test]
    fn search_obs_maps_open_to_new_and_review() {
        let collection = format!("<collection matches=\"1\">\n{REQUEST_XML}\n</collection>");
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/search/request?match=state%5B%40name%3D%27new%27%20or%20%40name%3D%27review%27%5D",
            &collection,
        );
        let obs = obs_client(&http);
        let client = PullRequestClient::new(Some(&obs), None);
        let query = PullRequestSearch {
            backend: Some(PullRequestBackend::Obs),
            states: vec![PullRequestStatus::Open],
            ..Default::default()
        };
        let summaries = client.search(&query).unwrap().summaries;
        assert_eq!(summaries.len(), 1);
    }

    #[test]
    fn search_obs_reads_a_project_only_incident() {
        // A superseded maintenance incident over a whole project
        // names no source package (request 107538, live): the
        // search parses it and reports the project as the source.
        let collection =
            format!("<collection matches=\"1\">\n{INCIDENT_REQUEST_XML}\n</collection>");
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/search/request?match=state%5B%40name%3D%27superseded%27%5D",
            &collection,
        );
        let obs = obs_client(&http);
        let client = PullRequestClient::new(Some(&obs), None);
        let query = PullRequestSearch {
            backend: Some(PullRequestBackend::Obs),
            states: vec![PullRequestStatus::Superseded],
            ..Default::default()
        };
        let summaries = client.search(&query).unwrap().summaries;
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].reference, PullRequestRef::Obs(107538));
        assert_eq!(summaries[0].status, PullRequestStatus::Superseded);
        assert_eq!(
            summaries[0].source.repository,
            "home:adrianSuSE:branches:OBS_Maintained:build"
        );
        assert_eq!(summaries[0].target.repository, "openSUSE:Maintenance");
    }

    #[test]
    fn search_obs_reads_a_project_only_release() {
        // A superseded release over a whole project names no
        // source package: the search parses it and reports the
        // project as the source.
        let collection =
            format!("<collection matches=\"1\">\n{RELEASE_REQUEST_XML}\n</collection>");
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/search/request?match=state%5B%40name%3D%27superseded%27%5D",
            &collection,
        );
        let obs = obs_client(&http);
        let client = PullRequestClient::new(Some(&obs), None);
        let query = PullRequestSearch {
            backend: Some(PullRequestBackend::Obs),
            states: vec![PullRequestStatus::Superseded],
            ..Default::default()
        };
        let summaries = client.search(&query).unwrap().summaries;
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].reference, PullRequestRef::Obs(107539));
        assert_eq!(summaries[0].status, PullRequestStatus::Superseded);
        assert_eq!(summaries[0].source.repository, "home:alice");
        assert_eq!(summaries[0].target.repository, "openSUSE:Maintenance");
    }

    #[test]
    fn search_obs_reads_a_project_only_maintenance_release() {
        // A superseded maintenance release over a whole project
        // names no source package: the search parses it and
        // reports the project as the source.
        let collection =
            format!("<collection matches=\"1\">\n{MAINTENANCE_RELEASE_REQUEST_XML}\n</collection>");
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/search/request?match=state%5B%40name%3D%27superseded%27%5D",
            &collection,
        );
        let obs = obs_client(&http);
        let client = PullRequestClient::new(Some(&obs), None);
        let query = PullRequestSearch {
            backend: Some(PullRequestBackend::Obs),
            states: vec![PullRequestStatus::Superseded],
            ..Default::default()
        };
        let summaries = client.search(&query).unwrap().summaries;
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].reference, PullRequestRef::Obs(107540));
        assert_eq!(summaries[0].status, PullRequestStatus::Superseded);
        assert_eq!(summaries[0].source.repository, "home:alice");
        assert_eq!(summaries[0].target.repository, "openSUSE:Maintenance");
    }

    #[test]
    fn search_obs_maps_merged_to_accepted_and_filters_creator() {
        let collection = "<collection matches=\"0\"></collection>".to_string();
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/search/request?match=%40creator%3D%27scarabeusiv%27%20and%20state%5B%40name%3D%27accepted%27%5D",
            &collection,
        );
        let obs = obs_client(&http);
        let client = PullRequestClient::new(Some(&obs), None);
        let query = PullRequestSearch {
            backend: Some(PullRequestBackend::Obs),
            states: vec![PullRequestStatus::Merged],
            creator: Some("scarabeusiv".to_string()),
            ..Default::default()
        };
        let summaries = client.search(&query).unwrap().summaries;
        assert!(summaries.is_empty());
    }

    #[test]
    fn search_closed_is_refused_when_obs_in_scope() {
        // OBS has no closed state: a closed filter with the OBS arm
        // in scope used to read OBS declined requests, which report
        // as `declined` — the filter never round-tripped. The search
        // fails as invalid input instead, and names the backend to
        // scope to. No HTTP call runs: the fake has no canned
        // responses, so any arm running would fail with a network
        // error, not the invalid-input error asserted here.
        let http = FakeHttp::new();
        let obs = obs_client(&http);
        let gitea = gitea_client(&http);
        let client = PullRequestClient::new(Some(&obs), Some(&gitea));
        for backend in [None, Some(PullRequestBackend::Obs)] {
            let query = PullRequestSearch {
                backend,
                states: vec![PullRequestStatus::Closed],
                ..Default::default()
            };
            let err = client
                .search(&query)
                .expect_err("a closed search with the OBS arm in scope must fail");
            assert_eq!(err.kind(), ErrorKind::InvalidInput);
            assert!(err.to_string().contains("--state closed"));
        }
        // Scoped to Gitea, the same filter is fine: the Gitea
        // arm can produce closed, so the state check passes
        // against the runnable arm.
        let query = PullRequestSearch {
            backend: Some(PullRequestBackend::Gitea),
            states: vec![PullRequestStatus::Closed],
            ..Default::default()
        };
        assert!(query.validate_states(&[PullRequestBackend::Gitea]).is_ok());
    }

    #[test]
    fn search_gitea_lists_one_repo_when_scoped() {
        let http = FakeHttp::new().with_get(
            "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls?state=open&page=1&limit=50",
            &format!("[{PR_JSON}]"),
        );
        let gitea = gitea_client(&http);
        let client = PullRequestClient::new(None, Some(&gitea));
        let query = PullRequestSearch {
            backend: Some(PullRequestBackend::Gitea),
            repo: Some(("openSUSE".to_string(), "geectl".to_string())),
            ..Default::default()
        };
        let summaries = client.search(&query).unwrap().summaries;
        assert_eq!(summaries.len(), 1);
        assert_eq!(
            summaries[0].reference,
            PullRequestRef::Gitea {
                owner: "openSUSE".to_string(),
                repo: "geectl".to_string(),
                number: 122,
            }
        );
        assert_eq!(summaries[0].status, PullRequestStatus::Open);
        assert_eq!(summaries[0].source.repository, "scarabeusiv/geectl");
    }

    #[test]
    fn search_gitea_searches_globally_and_filters_states() {
        let merged_123 = PR_JSON
            .replace("\"number\": 122", "\"number\": 123")
            .replace("\"state\": \"open\"", "\"state\": \"closed\"")
            .replace("\"merged\": false", "\"merged\": true");
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/issues/search?type=pulls&state=all&page=1&limit=50",
                &format!(
                    "[{}, {}, {}]",
                    issue_json(122, "open", false, "scarabeusiv"),
                    issue_json(123, "closed", true, "scarabeusiv"),
                    issue_json(124, "closed", false, "scarabeusiv"),
                ),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                PR_JSON,
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/123",
                &merged_123,
            );
        let gitea = gitea_client(&http);
        let client = PullRequestClient::new(None, Some(&gitea));
        let query = PullRequestSearch {
            backend: Some(PullRequestBackend::Gitea),
            states: vec![PullRequestStatus::Open, PullRequestStatus::Merged],
            ..Default::default()
        };
        let summaries = client.search(&query).unwrap().summaries;
        // Open and merged stay; closed-unmerged is filtered out.
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].status, PullRequestStatus::Open);
        assert_eq!(summaries[1].status, PullRequestStatus::Merged);
        assert_eq!(
            summaries[1].reference,
            PullRequestRef::Gitea {
                owner: "openSUSE".to_string(),
                repo: "geectl".to_string(),
                number: 123,
            }
        );
        // The surviving items are read back, so both carry the
        // endpoints the repo-scoped list answers; the dropped
        // closed-unmerged item costs no read.
        assert_eq!(summaries[0].source.repository, "scarabeusiv/geectl");
        assert_eq!(
            summaries[0].source.branch.as_deref(),
            Some("change-review-state")
        );
        assert_eq!(summaries[0].target.repository, "openSUSE/geectl");
        assert_eq!(summaries[0].target.branch.as_deref(), Some("main"));
        assert_eq!(summaries[1].source.repository, "scarabeusiv/geectl");
        assert_eq!(summaries[1].target.repository, "openSUSE/geectl");
    }

    #[test]
    fn search_gitea_skips_a_failed_read_back_and_reports_it() {
        // A read-back that fails as not-found skips that item and
        // reports it instead of failing the whole search: the surviving
        // item still carries its endpoints, and the skipped item
        // carries the reference and the error.
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/issues/search?type=pulls&state=all&page=1&limit=50",
                &format!(
                    "[{}, {}]",
                    issue_json(122, "open", false, "scarabeusiv"),
                    issue_json(123, "open", false, "scarabeusiv"),
                ),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                PR_JSON,
            )
            .with_get_error(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/123",
                ErrorKind::NotFound,
            );
        let gitea = gitea_client(&http);
        let client = PullRequestClient::new(None, Some(&gitea));
        let query = PullRequestSearch {
            backend: Some(PullRequestBackend::Gitea),
            states: vec![PullRequestStatus::Open, PullRequestStatus::Merged],
            ..Default::default()
        };
        let result = client.search(&query).unwrap();
        assert_eq!(result.summaries.len(), 1);
        assert_eq!(
            result.summaries[0].reference,
            PullRequestRef::Gitea {
                owner: "openSUSE".to_string(),
                repo: "geectl".to_string(),
                number: 122,
            }
        );
        assert_eq!(result.skipped_items.len(), 1);
        assert_eq!(
            result.skipped_items[0].reference,
            PullRequestRef::Gitea {
                owner: "openSUSE".to_string(),
                repo: "geectl".to_string(),
                number: 123,
            }
        );
        assert_eq!(result.skipped_items[0].kind, ErrorKind::NotFound);
        assert!(
            !result.skipped_items[0].error.is_empty(),
            "the skipped item must carry the error: {:?}",
            result.skipped_items[0]
        );
    }

    #[test]
    fn search_gitea_propagates_a_systemic_read_back_failure() {
        // Only a not-found read-back skips: a server failure
        // aborts the search instead of landing in `skipped_items`
        // with exit 0 and partial results.
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/issues/search?type=pulls&state=all&page=1&limit=50",
                &format!(
                    "[{}, {}]",
                    issue_json(122, "open", false, "scarabeusiv"),
                    issue_json(123, "open", false, "scarabeusiv"),
                ),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                PR_JSON,
            )
            .with_get_error(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/123",
                ErrorKind::ServerError,
            );
        let gitea = gitea_client(&http);
        let client = PullRequestClient::new(None, Some(&gitea));
        let query = PullRequestSearch {
            backend: Some(PullRequestBackend::Gitea),
            states: vec![PullRequestStatus::Open, PullRequestStatus::Merged],
            ..Default::default()
        };
        let err = client.search(&query).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
    }

    #[test]
    fn search_gitea_read_back_stops_past_the_cap() {
        // The global search reads each surviving item back, so
        // the read-backs are bounded: past 1000 the search fails
        // naming the search to narrow, and the 1001st item is
        // never read.
        let mut issues = Vec::new();
        for number in 1..=1001u64 {
            issues.push(issue_json(number, "open", false, "scarabeusiv"));
        }
        let mut http = FakeHttp::new();
        for page in 1..=21u32 {
            let start = ((page - 1) * 50) as usize;
            let end = (start + 50).min(issues.len());
            let url = format!(
                "https://src.opensuse.org/api/v1/repos/issues/search?type=pulls&state=all&page={page}&limit=50"
            );
            http = http.with_get(&url, &format!("[{}]", issues[start..end].join(", ")));
        }
        for number in 1..=1000u64 {
            let url =
                format!("https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/{number}");
            let pr = PR_JSON.replace("\"number\": 122", &format!("\"number\": {number}"));
            http = http.with_get(&url, &pr);
        }
        let gitea = gitea_client(&http);
        let client = PullRequestClient::new(None, Some(&gitea));
        let query = PullRequestSearch {
            backend: Some(PullRequestBackend::Gitea),
            states: vec![PullRequestStatus::Open, PullRequestStatus::Merged],
            ..Default::default()
        };
        let err = client.search(&query).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::SearchTooBroad);
        assert_eq!(
            http.get_calls()
                .iter()
                .filter(|(url, _)| url.contains("/pulls/"))
                .count(),
            1000
        );
    }

    #[test]
    fn search_gitea_stops_past_the_endpoint_page_cap() {
        // The search-endpoint read is bounded like the read-backs:
        // 100 full pages in, the 101st page is fetched to prove
        // the search is longer — one more issue on it fails
        // naming the search to narrow, before any read-back, so
        // the read-back cap never gets a chance to trip.
        let mut issues = Vec::new();
        for number in 1..=5001u64 {
            issues.push(issue_json(number, "open", false, "scarabeusiv"));
        }
        let mut http = FakeHttp::new();
        for page in 1..=101u32 {
            let start = ((page - 1) * 50) as usize;
            let end = (start + 50).min(issues.len());
            let url = format!(
                "https://src.opensuse.org/api/v1/repos/issues/search?type=pulls&state=open&page={page}&limit=50"
            );
            http = http.with_get(&url, &format!("[{}]", issues[start..end].join(", ")));
        }
        let gitea = gitea_client(&http);
        let client = PullRequestClient::new(None, Some(&gitea));
        let query = PullRequestSearch {
            backend: Some(PullRequestBackend::Gitea),
            ..Default::default()
        };
        let err = client.search(&query).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::SearchTooBroad);
        assert!(
            err.to_string()
                .contains("exceeds the bounded read of 100 pages"),
            "the bound error must be the endpoint bound, not the read-back cap; got {err}"
        );
        assert_eq!(http.get_calls().len(), 101);
    }

    #[test]
    fn search_gitea_closed_reads_closed() {
        // The Gitea side of the closed asymmetry: `--state closed`
        // queries the closed wire state and the summaries report
        // as `closed`, unlike the OBS arm, which reports declined.
        let closed_124 = PR_JSON
            .replace("\"number\": 122", "\"number\": 124")
            .replace("\"state\": \"open\"", "\"state\": \"closed\"");
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/issues/search?type=pulls&state=closed&page=1&limit=50",
                &format!("[{}]", issue_json(124, "closed", false, "scarabeusiv")),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/124",
                &closed_124,
            );
        let gitea = gitea_client(&http);
        let client = PullRequestClient::new(None, Some(&gitea));
        let query = PullRequestSearch {
            backend: Some(PullRequestBackend::Gitea),
            states: vec![PullRequestStatus::Closed],
            ..Default::default()
        };
        let summaries = client.search(&query).unwrap().summaries;
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].status, PullRequestStatus::Closed);
        assert_eq!(summaries[0].source.repository, "scarabeusiv/geectl");
    }

    #[test]
    fn search_gitea_scopes_creator_server_side() {
        // The creator reaches the server as `created_by`: the
        // mock URL pins the parameter, so a search that dropped
        // it would answer nothing. The answer carries another
        // author's pull request too, so the client-side retain
        // is what drops it: an older server silently ignoring
        // `created_by` still answers only the creator.
        let plusky_123 = PR_JSON
            .replace("\"number\": 122", "\"number\": 123")
            .replace("\"login\": \"scarabeusiv\"", "\"login\": \"plusky\"");
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/issues/search?type=pulls&state=open&created_by=plusky&page=1&limit=50",
                &format!(
                    "[{}, {}]",
                    issue_json(123, "open", false, "plusky"),
                    issue_json(124, "open", false, "scarabeusiv"),
                ),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/123",
                &plusky_123,
            );
        let gitea = gitea_client(&http);
        let client = PullRequestClient::new(None, Some(&gitea));
        let query = PullRequestSearch {
            backend: Some(PullRequestBackend::Gitea),
            creator: Some("plusky".to_string()),
            ..Default::default()
        };
        let summaries = client.search(&query).unwrap().summaries;
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].author, "plusky");
        assert_eq!(
            summaries[0].reference,
            PullRequestRef::Gitea {
                owner: "openSUSE".to_string(),
                repo: "geectl".to_string(),
                number: 123,
            }
        );
    }

    #[test]
    fn search_gitea_repo_scoped_creator_filters_client_side() {
        // The repo-scoped list has no author filter, so the
        // creator is still filtered client-side there: the list
        // answers every pull request of the repo and the retain
        // drops the other authors.
        let other = PR_JSON
            .replace("\"number\": 122", "\"number\": 123")
            .replace("\"login\": \"scarabeusiv\"", "\"login\": \"plusky\"");
        let http = FakeHttp::new().with_get(
            "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls?state=open&page=1&limit=50",
            &format!("[{PR_JSON}, {other}]"),
        );
        let gitea = gitea_client(&http);
        let client = PullRequestClient::new(None, Some(&gitea));
        let query = PullRequestSearch {
            backend: Some(PullRequestBackend::Gitea),
            repo: Some(("openSUSE".to_string(), "geectl".to_string())),
            creator: Some("plusky".to_string()),
            ..Default::default()
        };
        let summaries = client.search(&query).unwrap().summaries;
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].author, "plusky");
    }

    #[test]
    fn search_runs_obs_first_then_gitea() {
        let collection = format!("<collection matches=\"1\">\n{REQUEST_XML}\n</collection>");
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/search/request?match=state%5B%40name%3D%27new%27%20or%20%40name%3D%27review%27%20or%20%40name%3D%27declined%27%5D",
                &collection,
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/issues/search?type=pulls&state=open&page=1&limit=50",
                &format!("[{}]", issue_json(122, "open", false, "scarabeusiv")),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                PR_JSON,
            );
        let obs = obs_client(&http);
        let gitea = gitea_client(&http);
        let client = PullRequestClient::new(Some(&obs), Some(&gitea));
        let summaries = client
            .search(&PullRequestSearch::default())
            .unwrap()
            .summaries;
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].reference, PullRequestRef::Obs(123));
        assert_eq!(
            summaries[1].reference,
            PullRequestRef::Gitea {
                owner: "openSUSE".to_string(),
                repo: "geectl".to_string(),
                number: 122,
            }
        );
    }

    #[test]
    fn search_backend_scopes_to_one_arm() {
        // OBS only, no Gitea arm at all: the search never touches
        // the missing arm.
        let collection = format!("<collection matches=\"1\">\n{REQUEST_XML}\n</collection>");
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/search/request?match=state%5B%40name%3D%27new%27%20or%20%40name%3D%27review%27%20or%20%40name%3D%27declined%27%5D",
            &collection,
        );
        let obs = obs_client(&http);
        let client = PullRequestClient::new(Some(&obs), None);
        let query = PullRequestSearch {
            backend: Some(PullRequestBackend::Obs),
            ..Default::default()
        };
        assert_eq!(client.search(&query).unwrap().summaries.len(), 1);

        // Gitea only, no OBS arm at all.
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/issues/search?type=pulls&state=open&page=1&limit=50",
                &format!("[{}]", issue_json(122, "open", false, "scarabeusiv")),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                PR_JSON,
            );
        let gitea = gitea_client(&http);
        let client = PullRequestClient::new(None, Some(&gitea));
        let query = PullRequestSearch {
            backend: Some(PullRequestBackend::Gitea),
            ..Default::default()
        };
        assert_eq!(client.search(&query).unwrap().summaries.len(), 1);
    }

    #[test]
    fn search_without_backend_runs_the_configured_arm() {
        // No backend means both arms run — but an arm without
        // credentials is skipped, so the search returns the
        // configured arm's results instead of failing on the
        // missing one. Only a search with no arm at all fails
        // closed.
        let collection = format!("<collection matches=\"1\">\n{REQUEST_XML}\n</collection>");
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/search/request?match=state%5B%40name%3D%27new%27%20or%20%40name%3D%27review%27%20or%20%40name%3D%27declined%27%5D",
                &collection,
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/issues/search?type=pulls&state=open&page=1&limit=50",
                &format!("[{}]", issue_json(122, "open", false, "scarabeusiv")),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                PR_JSON,
            );
        let obs = obs_client(&http);
        let gitea = gitea_client(&http);
        let query = PullRequestSearch::default();
        // OBS only: the unscoped search runs the OBS arm and
        // names Gitea as skipped in the result.
        let result = PullRequestClient::new(Some(&obs), None)
            .search(&query)
            .unwrap();
        let summaries = result.summaries;
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].reference, PullRequestRef::Obs(123));
        assert_eq!(result.searched, vec![PullRequestBackend::Obs]);
        assert_eq!(result.skipped, vec![PullRequestBackend::Gitea]);
        // Gitea only: the mirror case.
        let result = PullRequestClient::new(None, Some(&gitea))
            .search(&query)
            .unwrap();
        let summaries = result.summaries;
        assert_eq!(summaries.len(), 1);
        assert_eq!(
            summaries[0].reference,
            PullRequestRef::Gitea {
                owner: "openSUSE".to_string(),
                repo: "geectl".to_string(),
                number: 122,
            }
        );
        assert_eq!(result.searched, vec![PullRequestBackend::Gitea]);
        assert_eq!(result.skipped, vec![PullRequestBackend::Obs]);
        // No arms at all: the search fails closed naming the
        // OBS credentials, the first arm in scope.
        let err = PullRequestClient::new(None, None)
            .search(&query)
            .expect_err("a search without arms must fail");
        assert_eq!(err.kind(), ErrorKind::ConfigError);
        assert!(
            err.to_string().contains("OBS credentials"),
            "the missing-arm error must name the credentials; got {err}"
        );
    }

    #[test]
    fn search_repo_scoped_search_needs_the_gitea_backend() {
        // A repo scopes the Gitea arm only: with no backend, or
        // with the OBS backend, the repo filter would be silently
        // ignored on the OBS arm, so the search fails as invalid
        // input instead. No HTTP call runs: the fake has no canned
        // responses, so any arm running would fail with a network
        // error, not the invalid-input error asserted here.
        let http = FakeHttp::new();
        let obs = obs_client(&http);
        let gitea = gitea_client(&http);
        let client = PullRequestClient::new(Some(&obs), Some(&gitea));
        for backend in [None, Some(PullRequestBackend::Obs)] {
            let query = PullRequestSearch {
                backend,
                repo: Some(("openSUSE".to_string(), "geectl".to_string())),
                ..Default::default()
            };
            let err = client
                .search(&query)
                .expect_err("a repo-scoped search without the Gitea backend must fail");
            assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        }
    }

    #[test]
    fn search_gitea_scopes_reviewer_server_side() {
        // The reviewer reaches the server as `review_requested`
        // once the login matches the token owner: the mock URLs
        // pin both the owner read and the parameter, so a search
        // that sent the wrong parameter would answer nothing. The
        // answer carries pull requests whose review was requested
        // of the token owner, whatever their author.
        let plusky_122 = PR_JSON.replace("\"login\": \"scarabeusiv\"", "\"login\": \"plusky\"");
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/user",
                "{\"login\": \"scarabeus_iv\", \"full_name\": \"Tomáš Chvátal\", \"email\": \"tomas.chvatal@gmail.com\"}",
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/issues/search?type=pulls&state=open&review_requested=true&page=1&limit=50",
                &format!("[{}]", issue_json(122, "open", false, "plusky")),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                &plusky_122,
            );
        let gitea = gitea_client(&http);
        let client = PullRequestClient::new(None, Some(&gitea));
        let query = PullRequestSearch {
            backend: Some(PullRequestBackend::Gitea),
            reviewer: Some("scarabeus_iv".to_string()),
            ..Default::default()
        };
        let summaries = client.search(&query).unwrap().summaries;
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].author, "plusky");
    }

    #[test]
    fn search_gitea_scopes_creator_and_reviewer_server_side() {
        // Creator and reviewer combine: both reach the server
        // (`created_by` and `review_requested`), so the answer
        // carries the creator's pull requests with review
        // requested of the token owner.
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/user",
                "{\"login\": \"scarabeus_iv\", \"full_name\": \"Tomáš Chvátal\", \"email\": \"tomas.chvatal@gmail.com\"}",
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/issues/search?type=pulls&state=open&created_by=plusky&review_requested=true&page=1&limit=50",
                &format!("[{}]", issue_json(123, "open", false, "plusky")),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/123",
                &PR_JSON
                    .replace("\"number\": 122", "\"number\": 123")
                    .replace("\"login\": \"scarabeusiv\"", "\"login\": \"plusky\""),
            );
        let gitea = gitea_client(&http);
        let client = PullRequestClient::new(None, Some(&gitea));
        let query = PullRequestSearch {
            backend: Some(PullRequestBackend::Gitea),
            creator: Some("plusky".to_string()),
            reviewer: Some("scarabeus_iv".to_string()),
            ..Default::default()
        };
        let summaries = client.search(&query).unwrap().summaries;
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].author, "plusky");
    }

    #[test]
    fn search_reviewer_other_than_token_owner_fails() {
        // The server filters review requests for the
        // authenticated user only, so a reviewer naming anyone
        // else fails as invalid input instead of searching
        // unfiltered: no search call runs, so the fake needs no
        // canned search response.
        let http = FakeHttp::new().with_get(
            "https://src.opensuse.org/api/v1/user",
            "{\"login\": \"scarabeus_iv\", \"full_name\": \"Tomáš Chvátal\", \"email\": \"tomas.chvatal@gmail.com\"}",
        );
        let gitea = gitea_client(&http);
        let client = PullRequestClient::new(None, Some(&gitea));
        let query = PullRequestSearch {
            backend: Some(PullRequestBackend::Gitea),
            reviewer: Some("plusky".to_string()),
            ..Default::default()
        };
        let err = client
            .search(&query)
            .expect_err("a reviewer other than the token owner must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn search_unscoped_reviewer_other_than_token_owner_fails_fast() {
        // An unscoped reviewer naming anyone but the token owner
        // fails before either arm runs: the OBS search never runs
        // (no canned OBS response), so its hits are not collected
        // and then discarded — the error names the OBS-only
        // spelling instead.
        let http = FakeHttp::new().with_get(
            "https://src.opensuse.org/api/v1/user",
            "{\"login\": \"scarabeus_iv\", \"full_name\": \"Tomáš Chvátal\", \"email\": \"tomas.chvatal@gmail.com\"}",
        );
        let obs = obs_client(&http);
        let gitea = gitea_client(&http);
        let client = PullRequestClient::new(Some(&obs), Some(&gitea));
        let query = PullRequestSearch {
            reviewer: Some("plusky".to_string()),
            ..Default::default()
        };
        let err = client
            .search(&query)
            .expect_err("an unscoped reviewer other than the token owner must fail fast");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("--backend obs"));
    }

    #[test]
    fn search_reviewer_and_repo_scopes_to_both() {
        // A reviewer-scoped repo search runs the global search
        // (the repo-scoped list has no reviewer filter) and the
        // retain scopes it to the repo: the answer carries a
        // pull request from another repo too, and only the
        // scoped repo survives.
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/user",
                "{\"login\": \"scarabeus_iv\", \"full_name\": \"Tomáš Chvátal\", \"email\": \"tomas.chvatal@gmail.com\"}",
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/issues/search?type=pulls&state=open&review_requested=true&page=1&limit=50",
                &format!(
                    "[{}, {}]",
                    issue_json(122, "open", false, "plusky"),
                    issue_json_in(123, "open", false, "plusky", "openSUSE/other"),
                ),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                &PR_JSON.replace("\"login\": \"scarabeusiv\"", "\"login\": \"plusky\""),
            );
        let gitea = gitea_client(&http);
        let client = PullRequestClient::new(None, Some(&gitea));
        let query = PullRequestSearch {
            backend: Some(PullRequestBackend::Gitea),
            repo: Some(("openSUSE".to_string(), "geectl".to_string())),
            reviewer: Some("scarabeus_iv".to_string()),
            ..Default::default()
        };
        let summaries = client.search(&query).unwrap().summaries;
        assert_eq!(summaries.len(), 1);
        assert_eq!(
            summaries[0].reference,
            PullRequestRef::Gitea {
                owner: "openSUSE".to_string(),
                repo: "geectl".to_string(),
                number: 122,
            }
        );
    }

    #[test]
    fn status_parses_its_spellings() {
        for (spelling, status) in [
            ("open", PullRequestStatus::Open),
            ("merged", PullRequestStatus::Merged),
            ("declined", PullRequestStatus::Declined),
            ("withdrawn", PullRequestStatus::Withdrawn),
            ("closed", PullRequestStatus::Closed),
            ("superseded", PullRequestStatus::Superseded),
            ("deleted", PullRequestStatus::Deleted),
        ] {
            assert_eq!(spelling.parse::<PullRequestStatus>().unwrap(), status);
            assert_eq!(status.as_str(), spelling);
        }
        for invalid in ["", "new", "review", "OPEN", "accepted", "revoked"] {
            assert!(
                invalid.parse::<PullRequestStatus>().is_err(),
                "{invalid:?} must not parse as a pull-request state"
            );
        }
    }

    #[test]
    fn backend_parses_its_spellings() {
        assert_eq!(
            "obs".parse::<PullRequestBackend>().unwrap(),
            PullRequestBackend::Obs
        );
        assert_eq!(
            "gitea".parse::<PullRequestBackend>().unwrap(),
            PullRequestBackend::Gitea
        );
        assert_eq!(PullRequestBackend::Obs.as_str(), "obs");
        assert_eq!(PullRequestBackend::Gitea.as_str(), "gitea");
        for invalid in ["", "github", "OBS", "gitea "] {
            assert!(
                invalid.parse::<PullRequestBackend>().is_err(),
                "{invalid:?} must not parse as a pull-request backend"
            );
        }
    }

    #[test]
    fn state_mapping_covers_every_unified_state() {
        // OBS arm: Open reads new/review, Closed reads declined
        // like Declined, the rest read as themselves; an empty
        // filter leaves the search at its default.
        assert_eq!(obs_states_for(&[]), None);
        assert_eq!(
            obs_states_for(&[PullRequestStatus::Open]),
            Some(vec![RequestState::New, RequestState::Review])
        );
        assert_eq!(
            obs_states_for(&[PullRequestStatus::Declined, PullRequestStatus::Closed]),
            Some(vec![RequestState::Declined])
        );
        assert_eq!(
            obs_states_for(&[PullRequestStatus::Withdrawn]),
            Some(vec![RequestState::Revoked])
        );
        assert_eq!(
            obs_states_for(&[PullRequestStatus::Superseded, PullRequestStatus::Deleted]),
            Some(vec![RequestState::Superseded, RequestState::Deleted])
        );
        // Gitea arm: open alone, closed alone, mixed, default.
        assert_eq!(gitea_state_for(&[]), GiteaPullRequestState::Open);
        assert_eq!(
            gitea_state_for(&[PullRequestStatus::Open]),
            GiteaPullRequestState::Open
        );
        assert_eq!(
            gitea_state_for(&[PullRequestStatus::Merged]),
            GiteaPullRequestState::Closed
        );
        assert_eq!(
            gitea_state_for(&[PullRequestStatus::Open, PullRequestStatus::Closed]),
            GiteaPullRequestState::All
        );
    }

    // --- Review-level act tests ---

    fn act_client<'a>(
        obs: Option<&'a ObsClient<'a>>,
        gitea: Option<&'a GiteaClient<'a>>,
    ) -> PullRequestClient<'a> {
        PullRequestClient::new(obs, gitea)
    }

    fn obs_ref() -> PullRequestRef {
        PullRequestRef::Obs(1398977)
    }

    fn gitea_ref() -> PullRequestRef {
        PullRequestRef::Gitea {
            owner: "openSUSE".to_string(),
            repo: "geectl".to_string(),
            number: 122,
        }
    }

    fn review_json(login: &str, state: &str) -> String {
        format!(
            r#"{{"id": 1, "user": {{"login": "{login}"}}, "state": "{state}", "body": "", "dismissed": false, "submitted_at": "2026-11-22T19:52:58Z"}}"#
        )
    }

    /// A reviews list with a pending user (bob), a pending team
    /// (probe-team), and a decided review (plusky, APPROVED).
    fn pending_reviews_json() -> String {
        r#"[{"id": 1, "user": {"login": "bob"}, "state": "REQUEST_REVIEW", "body": "", "dismissed": false}, {"id": 2, "user": null, "team": {"id": 3, "name": "probe-team", "description": "", "permission": "none", "units": [], "units_map": {}, "includes_all_repositories": false, "can_create_org_repo": false}, "state": "REQUEST_REVIEW", "body": "", "dismissed": false}, {"id": 3, "user": {"login": "plusky"}, "state": "APPROVED", "body": "", "dismissed": false}]"#
            .to_string()
    }

    fn comments_xml() -> String {
        r#"<comments><comment id="7" who="scarabeus_iv" when="2026-11-22T19:52:58Z">Looks good.</comment></comments>"#
            .to_string()
    }

    #[test]
    fn approve_obs_posts_changereviewstate_as_the_acting_user() {
        let http = FakeHttp::new().with_post(
            "https://api.opensuse.org/request/1398977?cmd=changereviewstate&newstate=accepted&by_user=scarabeus_iv",
            "<status code=\"ok\" />",
        );
        let obs = obs_client(&http);
        let opinion = act_client(Some(&obs), None)
            .approve(
                &obs_ref(),
                None,
                Some("Looks good."),
                None,
                &DryRun::new(false),
            )
            .unwrap()
            .unwrap();
        assert_eq!(opinion.reviewer, "user scarabeus_iv");
        assert_eq!(opinion.state, OpinionState::Approved);
        assert_eq!(opinion.comment, "Looks good.");
        let calls = http.post_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, "Looks good.");
        assert!(calls[0].2);
    }

    #[test]
    fn approve_obs_as_a_group_carries_the_group() {
        let http = FakeHttp::new().with_post(
            "https://api.opensuse.org/request/1398977?cmd=changereviewstate&newstate=accepted&by_group=reviewers",
            "<status code=\"ok\" />",
        );
        let obs = obs_client(&http);
        let target = ReviewTarget::new(None, Some("reviewers"), None, None).unwrap();
        let opinion = act_client(Some(&obs), None)
            .approve(
                &obs_ref(),
                Some(&target),
                Some("Looks good."),
                None,
                &DryRun::new(false),
            )
            .unwrap()
            .unwrap();
        assert_eq!(opinion.reviewer, "group reviewers");
        assert_eq!(opinion.group.as_deref(), Some("reviewers"));
        assert_eq!(opinion.team_id, None);
        assert_eq!(opinion.state, OpinionState::Approved);
        assert_eq!(http.post_calls().len(), 1);
    }

    #[test]
    fn approve_obs_dry_run_posts_nothing() {
        let http = FakeHttp::new().with_post(
            "https://api.opensuse.org/request/1398977?cmd=changereviewstate&newstate=accepted&by_user=scarabeus_iv",
            "<status code=\"ok\" />",
        );
        let obs = obs_client(&http);
        let dry = DryRun::new(true);
        let opinion = act_client(Some(&obs), None)
            .approve(&obs_ref(), None, Some("Looks good."), None, &dry)
            .unwrap();
        assert!(opinion.is_none());
        assert!(http.post_calls().is_empty());
        assert_eq!(dry.plan().len(), 1);
        assert!(dry.plan()[0].contains("to accepted"));
    }

    #[test]
    fn request_changes_obs_posts_declined() {
        let http = FakeHttp::new().with_post(
            "https://api.opensuse.org/request/1398977?cmd=changereviewstate&newstate=declined&by_user=scarabeus_iv",
            "<status code=\"ok\" />",
        );
        let obs = obs_client(&http);
        let opinion = act_client(Some(&obs), None)
            .request_changes(
                &obs_ref(),
                None,
                Some("Needs work."),
                None,
                &DryRun::new(false),
            )
            .unwrap()
            .unwrap();
        assert_eq!(opinion.state, OpinionState::ChangesRequested);
        assert_eq!(opinion.comment, "Needs work.");
    }

    #[test]
    fn approve_obs_with_an_explicit_target_uses_it() {
        let http = FakeHttp::new().with_post(
            "https://api.opensuse.org/request/1398977?cmd=changereviewstate&newstate=accepted&by_user=Admin",
            "<status code=\"ok\" />",
        );
        let obs = obs_client(&http);
        let target = ReviewTarget::new(Some("Admin"), None, None, None).unwrap();
        let opinion = act_client(Some(&obs), None)
            .approve(&obs_ref(), Some(&target), None, None, &DryRun::new(false))
            .unwrap()
            .unwrap();
        assert_eq!(opinion.reviewer, "user Admin");
        assert_eq!(opinion.comment, "");
    }

    #[test]
    fn approve_gitea_posts_the_event() {
        let http = FakeHttp::new().with_post(
            "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews",
            &review_json("plusky", "APPROVED"),
        );
        let gitea = gitea_client(&http);
        let opinion = act_client(None, Some(&gitea))
            .approve(
                &gitea_ref(),
                None,
                Some("Looks good."),
                None,
                &DryRun::new(false),
            )
            .unwrap()
            .unwrap();
        assert_eq!(opinion.reviewer, "plusky");
        assert_eq!(opinion.state, OpinionState::Approved);
        let calls = http.post_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, r#"{"event":"APPROVED","body":"Looks good."}"#);
    }

    #[test]
    fn approve_gitea_refuses_a_target() {
        let http = FakeHttp::new();
        let gitea = gitea_client(&http);
        let target = ReviewTarget::new(Some("bob"), None, None, None).unwrap();
        let err = act_client(None, Some(&gitea))
            .approve(&gitea_ref(), Some(&target), None, None, &DryRun::new(false))
            .expect_err("a target on a Gitea ref must fail");
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(err.to_string().contains("--user bob"));
        let target = ReviewTarget::new(None, Some("reviewers"), None, None).unwrap();
        let err = act_client(None, Some(&gitea))
            .approve(&gitea_ref(), Some(&target), None, None, &DryRun::new(false))
            .expect_err("a group target on a Gitea ref must fail");
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(err.to_string().contains("--group reviewers"));
        let target = ReviewTarget::new(None, None, Some("openSUSE:Factory"), None).unwrap();
        let err = act_client(None, Some(&gitea))
            .approve(&gitea_ref(), Some(&target), None, None, &DryRun::new(false))
            .expect_err("a project target on a Gitea ref must fail");
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(err.to_string().contains("--project openSUSE:Factory"));
        // `ReviewTarget::new` refuses a package without its project,
        // so a package-only target is built literally: the only way
        // to reach the package branch of the refusal.
        let target = ReviewTarget {
            by_user: None,
            by_group: None,
            by_project: None,
            by_package: Some("vim".to_string()),
        };
        let err = act_client(None, Some(&gitea))
            .approve(&gitea_ref(), Some(&target), None, None, &DryRun::new(false))
            .expect_err("a package target on a Gitea ref must fail");
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(err.to_string().contains("--package vim"));
    }

    const HEAD_SHA: &str = "e490820bfabf010f5f267335067a52757aca72af";
    const OTHER_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    /// `PR_JSON` with the head commit replaced: the first
    /// `"sha"` in the fixture is the head (the head object
    /// precedes the base), so replacing one occurrence touches
    /// the head only and the base keeps its SHA.
    fn pr_json_with_head(head: &str) -> String {
        PR_JSON.replacen(
            "\"sha\": \"e490820bfabf010f5f267335067a52757aca72af2f62b02e38dad0d43a50f7aa\"",
            &format!("\"sha\": \"{head}\""),
            1,
        )
    }

    #[test]
    fn diff_obs_delegates_to_request_diff() {
        let http = FakeHttp::new().with_post(
            "https://api.opensuse.org/request/1398977?cmd=diff",
            "diff --git a/foo b/foo\n",
        );
        let obs = obs_client(&http);
        let diff = PullRequestClient::new(Some(&obs), None)
            .diff(&obs_ref(), false)
            .unwrap();
        assert_eq!(diff, "diff --git a/foo b/foo\n");
    }

    #[test]
    fn diff_obs_xml_passes_view_xml() {
        let http = FakeHttp::new().with_post(
            "https://api.opensuse.org/request/1398977?cmd=diff&view=xml",
            "<request id=\"1398977\"></request>",
        );
        let obs = obs_client(&http);
        let diff = PullRequestClient::new(Some(&obs), None)
            .diff(&obs_ref(), true)
            .unwrap();
        assert_eq!(diff, "<request id=\"1398977\"></request>");
    }

    #[test]
    fn diff_gitea_returns_the_unified_diff() {
        let diff = "diff --git a/foo.txt b/foo.txt\n--- a/foo.txt\n+++ b/foo.txt\n@@ -1 +1 @@\n-old\n+new\n";
        let http = FakeHttp::new().with_get(
            "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122.diff",
            diff,
        );
        let gitea = gitea_client(&http);
        let got = PullRequestClient::new(None, Some(&gitea))
            .diff(&gitea_ref(), false)
            .unwrap();
        assert_eq!(got, diff);
    }

    #[test]
    fn diff_gitea_with_xml_is_refused() {
        let http = FakeHttp::new();
        let gitea = gitea_client(&http);
        let err = PullRequestClient::new(None, Some(&gitea))
            .diff(&gitea_ref(), true)
            .expect_err("--xml on a Gitea ref must fail");
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(err.to_string().contains("--xml"));
        assert!(http.get_calls().is_empty());
    }

    #[test]
    fn approve_gitea_with_matching_commit_posts_commit_id() {
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                &pr_json_with_head(HEAD_SHA),
            )
            .with_post(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews",
                &review_json("plusky", "APPROVED"),
            );
        let gitea = gitea_client(&http);
        let opinion = act_client(None, Some(&gitea))
            .approve(
                &gitea_ref(),
                None,
                Some("Looks good."),
                Some(HEAD_SHA),
                &DryRun::new(false),
            )
            .unwrap()
            .unwrap();
        assert_eq!(opinion.reviewer, "plusky");
        assert_eq!(opinion.state, OpinionState::Approved);
        let calls = http.post_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].1,
            format!(
                "{{\"event\":\"APPROVED\",\"body\":\"Looks good.\",\"commit_id\":\"{HEAD_SHA}\"}}"
            )
        );
    }

    #[test]
    fn approve_gitea_with_stale_commit_is_refused() {
        let http = FakeHttp::new().with_get(
            "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
            &pr_json_with_head(HEAD_SHA),
        );
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .approve(
                &gitea_ref(),
                None,
                Some("Looks good."),
                Some(OTHER_SHA),
                &DryRun::new(false),
            )
            .expect_err("a stale commit must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains(OTHER_SHA));
        assert!(err.to_string().contains(HEAD_SHA));
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn approve_gitea_with_malformed_commit_is_refused() {
        let http = FakeHttp::new();
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .approve(
                &gitea_ref(),
                None,
                None,
                Some("not-a-sha"),
                &DryRun::new(false),
            )
            .expect_err("a malformed commit must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("not a full commit SHA"));
        assert!(http.get_calls().is_empty());
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn approve_gitea_with_uppercase_commit_is_refused() {
        let http = FakeHttp::new();
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .approve(
                &gitea_ref(),
                None,
                None,
                Some("E490820BFABF010F5F267335067A52757ACA72AF"),
                &DryRun::new(false),
            )
            .expect_err("an uppercase commit must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("not a full commit SHA"));
        assert!(err.to_string().contains("lowercase"));
        assert!(http.get_calls().is_empty());
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn approve_obs_with_commit_is_refused() {
        let http = FakeHttp::new();
        let obs = obs_client(&http);
        let err = act_client(Some(&obs), None)
            .approve(&obs_ref(), None, None, Some(HEAD_SHA), &DryRun::new(false))
            .expect_err("a commit on an OBS ref must fail");
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(err.to_string().contains("--commit"));
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn approve_gitea_with_commit_dry_run_reads_the_head_but_posts_nothing() {
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                &pr_json_with_head(HEAD_SHA),
            )
            .with_post(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews",
                &review_json("plusky", "APPROVED"),
            );
        let gitea = gitea_client(&http);
        let dry = DryRun::new(true);
        let opinion = act_client(None, Some(&gitea))
            .approve(
                &gitea_ref(),
                None,
                Some("Looks good."),
                Some(HEAD_SHA),
                &dry,
            )
            .unwrap();
        assert!(opinion.is_none());
        assert!(http.post_calls().is_empty());
        assert_eq!(http.get_calls().len(), 1);
        assert_eq!(dry.plan().len(), 1);
        assert!(dry.plan()[0].contains(HEAD_SHA));
    }

    #[test]
    fn comment_obs_re_reads_the_posted_comment() {
        let http = FakeHttp::new()
            .with_post(
                "https://api.opensuse.org/comments/request/1398977",
                "<status code=\"ok\" />",
            )
            .with_get_sequence(
                "https://api.opensuse.org/comments/request/1398977",
                &["<comments></comments>", &comments_xml()],
            );
        let obs = obs_client(&http);
        let comment = act_client(Some(&obs), None)
            .comment(&obs_ref(), "Looks good.", None, &DryRun::new(false))
            .unwrap()
            .unwrap();
        assert_eq!(comment.id, 7);
        assert_eq!(comment.author, "scarabeus_iv");
        assert_eq!(comment.body, "Looks good.");
        assert_eq!(comment.parent_id, None);
    }

    #[test]
    fn comment_obs_re_read_without_a_match_is_a_server_error() {
        let http = FakeHttp::new()
            .with_post(
                "https://api.opensuse.org/comments/request/1398977",
                "<status code=\"ok\" />",
            )
            .with_get_sequence(
                "https://api.opensuse.org/comments/request/1398977",
                &[
                    "<comments></comments>",
                    r#"<comments><comment id="7" who="scarabeus_iv" when="2026-11-22T19:52:58Z">Something else.</comment></comments>"#,
                ],
            );
        let obs = obs_client(&http);
        let err = act_client(Some(&obs), None)
            .comment(&obs_ref(), "Looks good.", None, &DryRun::new(false))
            .expect_err("a re-read with no matching comment must fail");
        assert_eq!(err.kind(), ErrorKind::ServerError);
        assert!(err
            .to_string()
            .contains("found no new comment by scarabeus_iv with the posted text"));
    }

    #[test]
    fn comment_obs_re_read_ignores_a_duplicate_older_than_the_baseline() {
        // The baseline read already carries the older duplicate
        // (id 7); the re-read adds the new comment (id 9). The
        // match takes the new one, not the older duplicate.
        let http = FakeHttp::new()
            .with_post(
                "https://api.opensuse.org/comments/request/1398977",
                "<status code=\"ok\" />",
            )
            .with_get_sequence(
                "https://api.opensuse.org/comments/request/1398977",
                &[
                    r#"<comments><comment id="7" who="scarabeus_iv" when="2026-11-22T19:52:58Z">Looks good.</comment></comments>"#,
                    r#"<comments><comment id="7" who="scarabeus_iv" when="2026-11-22T19:52:58Z">Looks good.</comment><comment id="9" who="scarabeus_iv" when="2026-11-22T19:53:58Z">Looks good.</comment></comments>"#,
                ],
            );
        let obs = obs_client(&http);
        let comment = act_client(Some(&obs), None)
            .comment(&obs_ref(), "Looks good.", None, &DryRun::new(false))
            .unwrap()
            .unwrap();
        assert_eq!(comment.id, 9);
        assert_eq!(comment.author, "scarabeus_iv");
        assert_eq!(comment.body, "Looks good.");
    }

    #[test]
    fn comment_obs_re_read_with_bearer_token_matches_by_body() {
        // A token carries no username, so the re-read matches the
        // posted comment by body alone: the newest comment with the
        // posted text wins, whoever wrote it.
        let http = FakeHttp::new()
            .with_post(
                "https://api.opensuse.org/comments/request/1398977",
                "<status code=\"ok\" />",
            )
            .with_get_sequence(
                "https://api.opensuse.org/comments/request/1398977",
                &[
                    "<comments></comments>",
                    r#"<comments><comment id="7" who="someone_else" when="2026-11-22T19:52:58Z">Looks good.</comment></comments>"#,
                ],
            );
        let obs = ObsClient::with_credentials(
            &http,
            Credentials::Bearer {
                token: "tok3n".to_string(),
            },
        )
        .unwrap();
        let comment = act_client(Some(&obs), None)
            .comment(&obs_ref(), "Looks good.", None, &DryRun::new(false))
            .unwrap()
            .unwrap();
        assert_eq!(comment.id, 7);
        assert_eq!(comment.author, "someone_else");
        assert_eq!(comment.body, "Looks good.");
    }

    #[test]
    fn comment_obs_re_read_with_bearer_token_without_a_match_is_a_server_error() {
        let http = FakeHttp::new()
            .with_post(
                "https://api.opensuse.org/comments/request/1398977",
                "<status code=\"ok\" />",
            )
            .with_get_sequence(
                "https://api.opensuse.org/comments/request/1398977",
                &[
                    "<comments></comments>",
                    r#"<comments><comment id="7" who="someone_else" when="2026-11-22T19:52:58Z">Something else.</comment></comments>"#,
                ],
            );
        let obs = ObsClient::with_credentials(
            &http,
            Credentials::Bearer {
                token: "tok3n".to_string(),
            },
        )
        .unwrap();
        let err = act_client(Some(&obs), None)
            .comment(&obs_ref(), "Looks good.", None, &DryRun::new(false))
            .expect_err("a re-read with no matching comment must fail");
        assert_eq!(err.kind(), ErrorKind::ServerError);
        assert!(err
            .to_string()
            .contains("found no new comment with the posted text"));
    }

    #[test]
    fn comment_obs_re_read_with_only_an_older_match_is_a_server_error() {
        // The only matching comment predates the post: the baseline
        // already carries it (id 9) and the re-read adds nothing new.
        // The old newest-match read would have returned it; the
        // baseline match refuses it.
        let http = FakeHttp::new()
            .with_post(
                "https://api.opensuse.org/comments/request/1398977",
                "<status code=\"ok\" />",
            )
            .with_get_sequence(
                "https://api.opensuse.org/comments/request/1398977",
                &[
                    r#"<comments><comment id="9" who="scarabeus_iv" when="2026-11-22T19:53:58Z">Looks good.</comment></comments>"#,
                    r#"<comments><comment id="9" who="scarabeus_iv" when="2026-11-22T19:53:58Z">Looks good.</comment></comments>"#,
                ],
            );
        let obs = obs_client(&http);
        let err = act_client(Some(&obs), None)
            .comment(&obs_ref(), "Looks good.", None, &DryRun::new(false))
            .expect_err("a re-read with only an older match must fail");
        assert_eq!(err.kind(), ErrorKind::ServerError);
        assert!(err
            .to_string()
            .contains("found no new comment by scarabeus_iv with the posted text"));
    }

    #[test]
    fn comment_obs_baseline_read_failure_fails_before_posting() {
        // The baseline read cannot be parsed, so the post never runs:
        // without the baseline the re-read could not tell the new
        // comment from an old duplicate.
        let http = FakeHttp::new()
            .with_post(
                "https://api.opensuse.org/comments/request/1398977",
                "<status code=\"ok\" />",
            )
            .with_get(
                "https://api.opensuse.org/comments/request/1398977",
                "not xml",
            );
        let obs = obs_client(&http);
        let err = act_client(Some(&obs), None)
            .comment(&obs_ref(), "Looks good.", None, &DryRun::new(false))
            .expect_err("a failed baseline read must fail");
        assert_eq!(err.kind(), ErrorKind::ServerError);
        assert!(err.to_string().contains("before commenting failed"));
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn comment_obs_empty_body_fails_before_any_read() {
        // An empty body fails in validation, before the baseline
        // read: no network read runs for a comment that says
        // nothing.
        let http = FakeHttp::new();
        let obs = obs_client(&http);
        let err = act_client(Some(&obs), None)
            .comment(&obs_ref(), "", None, &DryRun::new(false))
            .expect_err("an empty comment must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(http.get_calls().is_empty());
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn comment_obs_blank_body_fails_before_any_read() {
        // A whitespace-only body fails like an empty one, before
        // the baseline read: no network read runs for a comment
        // that says nothing.
        let http = FakeHttp::new();
        let obs = obs_client(&http);
        let err = act_client(Some(&obs), None)
            .comment(&obs_ref(), "   ", None, &DryRun::new(false))
            .expect_err("a blank comment must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(http.get_calls().is_empty());
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn comment_obs_bad_parent_fails_before_any_read() {
        // A malformed parent fails in validation, before the
        // baseline read: no network read runs for a reply that
        // names no comment.
        let http = FakeHttp::new();
        let obs = obs_client(&http);
        let err = act_client(Some(&obs), None)
            .comment(
                &obs_ref(),
                "Looks good.",
                Some("not-a-number"),
                &DryRun::new(false),
            )
            .expect_err("a malformed parent must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(http.get_calls().is_empty());
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn comment_obs_re_read_matches_the_parent() {
        // A reply matches only the comment threaded under its
        // parent: the re-read carries the new reply (id 9,
        // parent 1) and the match returns it with its parent.
        let http = FakeHttp::new()
            .with_post(
                "https://api.opensuse.org/comments/request/1398977?parent_id=1",
                "<status code=\"ok\" />",
            )
            .with_get_sequence(
                "https://api.opensuse.org/comments/request/1398977",
                &[
                    "<comments></comments>",
                    r#"<comments><comment id="9" parent="1" who="scarabeus_iv" when="2026-11-22T19:53:58Z">Looks good.</comment></comments>"#,
                ],
            );
        let obs = obs_client(&http);
        let comment = act_client(Some(&obs), None)
            .comment(&obs_ref(), "Looks good.", Some("1"), &DryRun::new(false))
            .unwrap()
            .unwrap();
        assert_eq!(comment.id, 9);
        assert_eq!(comment.parent_id, Some(1));
    }

    #[test]
    fn comment_obs_re_read_ignores_a_same_body_comment_with_another_parent() {
        // A same-body top-level comment is not the reply that was
        // posted under parent 1: the re-read finds no match.
        let http = FakeHttp::new()
            .with_post(
                "https://api.opensuse.org/comments/request/1398977?parent_id=1",
                "<status code=\"ok\" />",
            )
            .with_get_sequence(
                "https://api.opensuse.org/comments/request/1398977",
                &[
                    "<comments></comments>",
                    r#"<comments><comment id="9" who="scarabeus_iv" when="2026-11-22T19:53:58Z">Looks good.</comment></comments>"#,
                ],
            );
        let obs = obs_client(&http);
        let err = act_client(Some(&obs), None)
            .comment(&obs_ref(), "Looks good.", Some("1"), &DryRun::new(false))
            .expect_err("a re-read with no comment under the parent must fail");
        assert_eq!(err.kind(), ErrorKind::ServerError);
        assert!(err
            .to_string()
            .contains("found no new comment by scarabeus_iv with the posted text"));
    }

    #[test]
    fn comment_obs_baseline_network_failure_keeps_its_kind() {
        // A baseline read that fails on the network keeps its kind
        // for retry classification instead of flattening to a
        // server error, and the post never runs.
        let http = FakeHttp::new()
            .with_post(
                "https://api.opensuse.org/comments/request/1398977",
                "<status code=\"ok\" />",
            )
            .with_get_error(
                "https://api.opensuse.org/comments/request/1398977",
                ErrorKind::NetworkError,
            );
        let obs = obs_client(&http);
        let err = act_client(Some(&obs), None)
            .comment(&obs_ref(), "Looks good.", None, &DryRun::new(false))
            .expect_err("a failed baseline read must fail");
        assert_eq!(err.kind(), ErrorKind::NetworkError);
        assert!(err.to_string().contains("before commenting failed"));
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn comment_obs_dry_run_posts_nothing() {
        let http = FakeHttp::new().with_post(
            "https://api.opensuse.org/comments/request/1398977",
            "<status code=\"ok\" />",
        );
        let obs = obs_client(&http);
        let comment = act_client(Some(&obs), None)
            .comment(&obs_ref(), "Looks good.", None, &DryRun::new(true))
            .unwrap();
        assert!(comment.is_none());
        assert!(http.post_calls().is_empty());
        assert!(http.get_calls().is_empty());
    }

    #[test]
    fn comment_gitea_posts_to_the_issue_thread() {
        let http = FakeHttp::new().with_post(
            "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/issues/122/comments",
            r#"{"id": 7, "user": {"login": "plusky"}, "body": "One nit.", "created_at": "2026-11-22T19:52:58Z"}"#,
        );
        let gitea = gitea_client(&http);
        let comment = act_client(None, Some(&gitea))
            .comment(&gitea_ref(), "One nit.", None, &DryRun::new(false))
            .unwrap()
            .unwrap();
        assert_eq!(comment.id, 7);
        assert_eq!(comment.author, "plusky");
        assert_eq!(comment.parent_id, None);
        assert_eq!(http.post_calls()[0].1, r#"{"body":"One nit."}"#);
    }

    #[test]
    fn comment_gitea_refuses_a_parent() {
        let http = FakeHttp::new();
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .comment(&gitea_ref(), "A reply.", Some("7"), &DryRun::new(false))
            .expect_err("a parent on a Gitea ref must fail");
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(err.to_string().contains("--parent 7"));
    }

    #[test]
    fn comment_gitea_empty_body_fails_before_any_post() {
        // An empty body fails in validation, before the post: no
        // network call runs for a comment that says nothing.
        let http = FakeHttp::new();
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .comment(&gitea_ref(), "", None, &DryRun::new(false))
            .expect_err("an empty comment must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn comment_gitea_blank_body_fails_before_any_post() {
        // A whitespace-only body fails like an empty one, before
        // the post: no network call runs for a comment that says
        // nothing.
        let http = FakeHttp::new();
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .comment(&gitea_ref(), "  \n\t ", None, &DryRun::new(false))
            .expect_err("a blank comment must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn edit_gitea_patches_title_and_body() {
        let http = FakeHttp::new()
            .with_patch(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                PR_JSON,
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                "[]",
            );
        let gitea = gitea_client(&http);
        let pr = act_client(None, Some(&gitea))
            .edit(
                &gitea_ref(),
                Some("New title"),
                Some("New body."),
                &DryRun::new(false),
            )
            .unwrap()
            .unwrap();
        assert_eq!(pr.title, "change_review_state");
        assert_eq!(pr.description, "A test PR body.");
        assert_eq!(pr.author, "scarabeusiv");
        assert!(pr.reviews.is_empty());
        let patches = http.patch_calls();
        assert_eq!(patches.len(), 1);
        assert_eq!(patches[0].1, r#"{"title":"New title","body":"New body."}"#);
    }

    #[test]
    fn edit_gitea_with_empty_body_clears_it() {
        let http = FakeHttp::new()
            .with_patch(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                PR_JSON,
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                "[]",
            );
        let gitea = gitea_client(&http);
        let pr = act_client(None, Some(&gitea))
            .edit(&gitea_ref(), None, Some(""), &DryRun::new(false))
            .unwrap()
            .unwrap();
        assert_eq!(pr.title, "change_review_state");
        let patches = http.patch_calls();
        assert_eq!(patches.len(), 1);
        assert_eq!(patches[0].1, r#"{"body":""}"#);
    }

    #[test]
    fn edit_gitea_fails_when_the_reviews_re_read_fails() {
        // The returned PR always carries its reviews: when their
        // fetch fails the edit fails, instead of returning the PR
        // with no reviews and the error recorded.
        let http = FakeHttp::new()
            .with_patch(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                PR_JSON,
            )
            .with_get_error(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                ErrorKind::NetworkError,
            );
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .edit(&gitea_ref(), Some("New title"), None, &DryRun::new(false))
            .expect_err("a failed reviews re-read must fail the edit");
        assert_eq!(err.kind(), ErrorKind::NetworkError);
        let patches = http.patch_calls();
        assert_eq!(patches.len(), 1);
        assert_eq!(patches[0].1, r#"{"title":"New title"}"#);
    }

    #[test]
    fn edit_gitea_attaches_the_re_read_reviews() {
        let http = FakeHttp::new()
            .with_patch(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                PR_JSON,
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                REVIEWS_JSON,
            );
        let gitea = gitea_client(&http);
        let pr = act_client(None, Some(&gitea))
            .edit(&gitea_ref(), Some("New title"), None, &DryRun::new(false))
            .unwrap()
            .unwrap();
        assert_eq!(pr.reviews.len(), 2);
        assert_eq!(pr.reviews[0].reviewer, "plusky");
        assert_eq!(pr.reviews[0].state, OpinionState::Approved);
        assert_eq!(pr.reviews[0].comment, "Looks good.");
    }

    #[test]
    fn edit_obs_without_title_or_body_is_refused_as_obs() {
        let http = FakeHttp::new();
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .edit(&obs_ref(), None, None, &DryRun::new(false))
            .expect_err("an OBS edit with nothing to change must fail as OBS");
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(err.to_string().contains("is an OBS submit request"));
    }

    #[test]
    fn edit_gitea_dry_run_patches_nothing() {
        let http = FakeHttp::new().with_patch(
            "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
            PR_JSON,
        );
        let gitea = gitea_client(&http);
        let dry = DryRun::new(true);
        let pr = act_client(None, Some(&gitea))
            .edit(&gitea_ref(), Some("New title"), None, &dry)
            .unwrap();
        assert!(pr.is_none());
        assert!(http.patch_calls().is_empty());
    }

    #[test]
    fn edit_obs_is_refused() {
        let http = FakeHttp::new();
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .edit(&obs_ref(), Some("New title"), None, &DryRun::new(false))
            .expect_err("an edit of an OBS submit request must fail");
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(err.to_string().contains("is an OBS submit request"));
    }

    #[test]
    fn edit_without_title_or_body_is_refused() {
        let http = FakeHttp::new();
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .edit(&gitea_ref(), None, None, &DryRun::new(false))
            .expect_err("an edit with nothing to change must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("--title or --body"));
    }

    #[test]
    fn edit_with_an_empty_title_is_refused() {
        let http = FakeHttp::new();
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .edit(&gitea_ref(), Some(""), None, &DryRun::new(false))
            .expect_err("an edit with an empty title must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("non-empty --title"));
    }

    fn build_outcomes() -> Vec<InstanceBuildResults> {
        vec![
            InstanceBuildResults {
                alias: "default".to_string(),
                api_url: "https://api.opensuse.org".to_string(),
                outcome: Ok(BuildResults {
                    state: Some("aaa".to_string()),
                    results: vec![
                        BuildResult {
                            project: "home:test".to_string(),
                            repository: "standard".to_string(),
                            arch: "x86_64".to_string(),
                            code: "published".to_string(),
                            state: "published".to_string(),
                            dirty: false,
                            details: None,
                            statuses: vec![PackageBuildStatus {
                                package: "foo".to_string(),
                                code: "succeeded".to_string(),
                                details: None,
                            }],
                        },
                        BuildResult {
                            project: "home:test".to_string(),
                            repository: "standard".to_string(),
                            arch: "aarch64".to_string(),
                            code: "published".to_string(),
                            state: "published".to_string(),
                            dirty: false,
                            details: None,
                            statuses: vec![PackageBuildStatus {
                                package: "foo".to_string(),
                                code: "failed".to_string(),
                                details: None,
                            }],
                        },
                    ],
                }),
            },
            InstanceBuildResults {
                alias: "local".to_string(),
                api_url: "http://127.0.0.1:3000".to_string(),
                outcome: Err(GeectlError::new(
                    ErrorKind::ServerError,
                    "the local instance refused the connection".to_string(),
                )),
            },
        ]
    }

    #[test]
    fn build_comment_body_renders_the_link_and_one_line_per_instance() {
        let link = "https://build.opensuse.org/package/show/home:test/foo";
        assert_eq!(
            build_comment_body("home:test", "foo", link, &build_outcomes()),
            "Build results for home:test/foo: https://build.opensuse.org/package/show/home:test/foo\n\ninstance: default (https://api.opensuse.org): standard/x86_64: succeeded, standard/aarch64: failed\ninstance: local (http://127.0.0.1:3000): error: server_error: the server returned an error (the local instance refused the connection)"
        );
    }

    #[test]
    fn build_comment_body_marks_dirty_and_reports_no_results() {
        let link = "https://build.opensuse.org/package/show/home:test/foo";
        let outcomes = vec![InstanceBuildResults {
            alias: "default".to_string(),
            api_url: "https://api.opensuse.org".to_string(),
            outcome: Ok(BuildResults {
                state: None,
                results: vec![
                    BuildResult {
                        project: "home:test".to_string(),
                        repository: "standard".to_string(),
                        arch: "x86_64".to_string(),
                        code: "published".to_string(),
                        state: "published".to_string(),
                        dirty: true,
                        details: None,
                        statuses: vec![PackageBuildStatus {
                            package: "foo".to_string(),
                            code: "succeeded".to_string(),
                            details: None,
                        }],
                    },
                    BuildResult {
                        project: "home:test".to_string(),
                        repository: "standard".to_string(),
                        arch: "ppc64le".to_string(),
                        code: "published".to_string(),
                        state: "published".to_string(),
                        dirty: false,
                        details: None,
                        statuses: vec![PackageBuildStatus {
                            package: "other".to_string(),
                            code: "succeeded".to_string(),
                            details: None,
                        }],
                    },
                ],
            }),
        }];
        assert_eq!(
            build_comment_body("home:test", "foo", link, &outcomes),
            "Build results for home:test/foo: https://build.opensuse.org/package/show/home:test/foo\n\ninstance: default (https://api.opensuse.org): standard/x86_64: succeeded (dirty)"
        );
        assert_eq!(
            build_comment_body("home:test", "bar", link, &outcomes),
            "Build results for home:test/bar: https://build.opensuse.org/package/show/home:test/foo\n\ninstance: default (https://api.opensuse.org): no results for bar"
        );
    }

    #[test]
    fn build_comment_refuses_an_obs_reference() {
        let err = act_client(None, None)
            .build_comment(
                &obs_ref(),
                "home:test",
                "foo",
                "https://build.opensuse.org/package/show/home:test/foo",
                &build_outcomes(),
                &DryRun::new(false),
            )
            .expect_err("an OBS ref takes no build-link comment");
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(err.to_string().contains("OBS submit request"));
    }

    #[test]
    fn build_comment_gitea_posts_once_with_the_rendered_body() {
        let outcomes = build_outcomes();
        let link = "https://build.opensuse.org/package/show/home:test/foo";
        let body = build_comment_body("home:test", "foo", link, &outcomes);
        let http = FakeHttp::new().with_post(
            "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/issues/122/comments",
            r#"{"id": 7, "user": {"login": "plusky"}, "body": "One nit.", "created_at": "2026-11-22T19:52:58Z"}"#,
        );
        let gitea = gitea_client(&http);
        let comment = act_client(None, Some(&gitea))
            .build_comment(
                &gitea_ref(),
                "home:test",
                "foo",
                link,
                &outcomes,
                &DryRun::new(false),
            )
            .unwrap()
            .unwrap();
        assert_eq!(comment.id, 7);
        assert_eq!(comment.author, "plusky");
        assert_eq!(http.post_calls().len(), 1);
        assert_eq!(
            http.post_calls()[0].1,
            serde_json::to_string(&serde_json::json!({ "body": body })).unwrap()
        );
    }

    #[test]
    fn build_comment_dry_run_posts_nothing() {
        let http = FakeHttp::new();
        let gitea = gitea_client(&http);
        let comment = act_client(None, Some(&gitea))
            .build_comment(
                &gitea_ref(),
                "home:test",
                "foo",
                "https://build.opensuse.org/package/show/home:test/foo",
                &build_outcomes(),
                &DryRun::new(true),
            )
            .unwrap();
        assert!(comment.is_none());
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn comments_obs_lists() {
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/comments/request/1398977",
            &comments_xml(),
        );
        let obs = obs_client(&http);
        let comments = act_client(Some(&obs), None).comments(&obs_ref()).unwrap();
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].id, 7);
        assert_eq!(comments[0].author, "scarabeus_iv");
    }

    #[test]
    fn comments_obs_surfaces_diff_comments() {
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/comments/request/1398977",
            r#"<comments><comment id="9" who="jengelh" when="2025-09-23T07:58:24Z">Inline comment for target: 'openSUSE:Factory/vim', file: 'src/vim.c', and line: 42:

please fix this</comment></comments>"#,
        );
        let obs = obs_client(&http);
        let comments = act_client(Some(&obs), None).comments(&obs_ref()).unwrap();
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].body, "please fix this");
        assert_eq!(
            comments[0].diff_target.as_deref(),
            Some("openSUSE:Factory/vim")
        );
        assert_eq!(comments[0].diff_file.as_deref(), Some("src/vim.c"));
        assert_eq!(comments[0].diff_line, Some(42));
    }

    #[test]
    fn comments_gitea_lists() {
        let http = FakeHttp::new().with_get(
            "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/issues/122/comments?page=1&limit=50",
            r#"[{"id": 7, "user": {"login": "plusky"}, "body": "One nit.", "created_at": "2026-11-22T19:52:58Z"}]"#,
        );
        let gitea = gitea_client(&http);
        let comments = act_client(None, Some(&gitea))
            .comments(&gitea_ref())
            .unwrap();
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].author, "plusky");
        assert_eq!(comments[0].body, "One nit.");
    }

    /// The staging-bot comment bodies below are verbatim live text
    /// (perl/perl-Font-TTF#1, perl/perl-Filter#2, 2026-12-04): the
    /// badge link names the staging project and package, the prose
    /// outcome names the project only.
    fn staging_comments_json() -> String {
        r#"[{"id": 7, "user": {"login": "plusky"}, "body": "One nit.", "created_at": "2026-12-04T06:00:00Z"}, {"id": 10, "user": {"login": "autogits_obs_staging_bot"}, "body": "![Build results](https://br.opensuse.org/status/home:autogits_obs_staging_bot:perl:PR:1305/perl-Font-TTF)\n", "created_at": "2026-12-04T07:04:32+01:00"}, {"id": 11, "user": {"login": "autogits_obs_staging_bot"}, "body": "Build successful, for more information go in https://build.opensuse.org/project/show/home:autogits_obs_staging_bot:perl:PR:1305.\n", "created_at": "2026-12-04T07:05:00+01:00"}]"#
            .to_string()
    }

    fn staging_comments_http(json: &str) -> FakeHttp {
        FakeHttp::new().with_get(
            "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/issues/122/comments?page=1&limit=50",
            json,
        )
    }

    #[test]
    fn staging_coordinates_resolves_from_the_badge_link() {
        let http = staging_comments_http(&staging_comments_json());
        let gitea = gitea_client(&http);
        let coords = act_client(None, Some(&gitea))
            .staging_coordinates(&gitea_ref())
            .unwrap();
        assert_eq!(coords.project, "home:autogits_obs_staging_bot:perl:PR:1305");
        assert_eq!(coords.package, "perl-Font-TTF");
    }

    #[test]
    fn staging_coordinates_latest_badge_link_wins() {
        let json = r#"[{"id": 10, "user": {"login": "autogits_obs_staging_bot"}, "body": "![Build results](https://br.opensuse.org/status/home:autogits_obs_staging_bot:perl:PR:1300/perl-Cache-FastMmap)\n", "created_at": "2026-12-04T06:00:00Z"}, {"id": 12, "user": {"login": "autogits_obs_staging_bot"}, "body": "![Build results](https://br.opensuse.org/status/home:autogits_obs_staging_bot:perl:PR:1305/perl-Font-TTF)\n", "created_at": "2026-12-04T07:04:32+01:00"}]"#;
        let http = staging_comments_http(json);
        let gitea = gitea_client(&http);
        let coords = act_client(None, Some(&gitea))
            .staging_coordinates(&gitea_ref())
            .unwrap();
        assert_eq!(coords.project, "home:autogits_obs_staging_bot:perl:PR:1305");
    }

    #[test]
    fn staging_coordinates_ignores_a_badge_link_from_another_author() {
        let json = r#"[{"id": 10, "user": {"login": "plusky"}, "body": "![Build results](https://br.opensuse.org/status/home:evil:PR:1/perl-Font-TTF)\n", "created_at": "2026-12-04T07:04:32+01:00"}]"#;
        let http = staging_comments_http(json);
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .staging_coordinates(&gitea_ref())
            .expect_err("a badge link from a user must not resolve staging");
        assert_eq!(err.kind(), ErrorKind::NotFound);
        assert!(err.to_string().contains("has not staged"));
    }

    #[test]
    fn staging_coordinates_bot_prose_without_a_badge_link_is_a_server_error() {
        // The prose outcome alone never resolves: it is English
        // prose, and a bot comment set with no badge link means the
        // bot's format changed.
        let json = r#"[{"id": 11, "user": {"login": "autogits_obs_staging_bot"}, "body": "Build successful, for more information go in https://build.opensuse.org/project/show/home:autogits_obs_staging_bot:perl:PR:1305.\n", "created_at": "2026-12-04T07:05:00+01:00"}]"#;
        let http = staging_comments_http(json);
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .staging_coordinates(&gitea_ref())
            .expect_err("prose alone must not resolve staging");
        assert_eq!(err.kind(), ErrorKind::ServerError);
        assert!(err.to_string().contains("format changed"));
    }

    #[test]
    fn staging_coordinates_no_bot_comment_is_not_found() {
        let json = r#"[{"id": 7, "user": {"login": "plusky"}, "body": "One nit.", "created_at": "2026-12-04T06:00:00Z"}]"#;
        let http = staging_comments_http(json);
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .staging_coordinates(&gitea_ref())
            .expect_err("no bot comment must not resolve staging");
        assert_eq!(err.kind(), ErrorKind::NotFound);
        assert!(err.to_string().contains("has not staged"));
    }

    #[test]
    fn staging_coordinates_malformed_badge_link_is_a_server_error() {
        let json = r#"[{"id": 10, "user": {"login": "autogits_obs_staging_bot"}, "body": "![Build results](https://br.opensuse.org/status/only-one-segment)\n", "created_at": "2026-12-04T07:04:32+01:00"}]"#;
        let http = staging_comments_http(json);
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .staging_coordinates(&gitea_ref())
            .expect_err("a malformed badge link must fail, never guess");
        assert_eq!(err.kind(), ErrorKind::ServerError);
        assert!(err.to_string().contains("does not name a staging project"));
    }

    #[test]
    fn staging_coordinates_obs_ref_is_refused() {
        let http = FakeHttp::new();
        let obs = obs_client(&http);
        let err = act_client(Some(&obs), None)
            .staging_coordinates(&obs_ref())
            .expect_err("an OBS ref must be refused");
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(err.to_string().contains("is an OBS submit request"));
    }

    /// The staged build's results matrix, shaped like the OBS
    /// `_result` answer for the staging project.
    fn staging_results_xml() -> &'static str {
        "<resultlist state=\"abc\"><result project=\"home:autogits_obs_staging_bot:perl:PR:1305\" repository=\"openSUSE_Factory\" arch=\"x86_64\" code=\"published\" state=\"published\"><status package=\"perl-Font-TTF\" code=\"unresolvable\"><details>nothing provides libfoo</details></status></result></resultlist>"
    }

    /// The staged package's source directory, with no link: the
    /// verdict judges the red on its own codes.
    fn staging_sources_xml() -> &'static str {
        "<directory><entry name=\"perl-Font-TTF.spec\"/></directory>"
    }

    #[test]
    fn build_status_reports_the_staged_verdict() {
        let http = staging_comments_http(&staging_comments_json())
            .with_get(
                "https://api.opensuse.org/build/home:autogits_obs_staging_bot:perl:PR:1305/_result?package=perl-Font-TTF&multibuild=1",
                staging_results_xml(),
            )
            .with_get(
                "https://api.opensuse.org/public/source/home:autogits_obs_staging_bot:perl:PR:1305/perl-Font-TTF",
                staging_sources_xml(),
            );
        let gitea = gitea_client(&http);
        let obs = obs_client(&http);
        let status = act_client(Some(&obs), Some(&gitea))
            .build_status(&gitea_ref(), &VerdictScope::default(), 0)
            .unwrap();
        assert_eq!(
            status.coordinates.project,
            "home:autogits_obs_staging_bot:perl:PR:1305"
        );
        assert_eq!(status.coordinates.package, "perl-Font-TTF");
        assert_eq!(status.outcome.verdict, crate::obs::BuildVerdict::Failed);
        assert_eq!(
            status.outcome.red,
            vec![(
                "unresolvable".to_string(),
                "openSUSE_Factory/x86_64".to_string(),
                "nothing provides libfoo".to_string(),
            )]
        );
        // One Gitea read (the comments) and two OBS reads (the
        // results matrix, then the link-origin directory).
        assert_eq!(http.get_calls().len(), 3);
    }

    #[test]
    fn build_status_obs_ref_is_refused() {
        let http = FakeHttp::new();
        let obs = obs_client(&http);
        let gitea = gitea_client(&http);
        let err = act_client(Some(&obs), Some(&gitea))
            .build_status(&obs_ref(), &VerdictScope::default(), 0)
            .expect_err("an OBS ref must be refused");
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(http.get_calls().is_empty());
    }

    #[test]
    fn build_status_without_obs_arm_fails_closed() {
        let http = staging_comments_http(&staging_comments_json());
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .build_status(&gitea_ref(), &VerdictScope::default(), 0)
            .expect_err("a missing OBS arm must fail closed");
        assert_eq!(err.kind(), ErrorKind::ConfigError);
        // The coordinates resolve first; only the verdict read is
        // missing its arm.
        assert_eq!(http.get_calls().len(), 1);
    }

    #[test]
    fn staging_reports_the_staging_matrix() {
        let http = staging_comments_http(&staging_comments_json()).with_get(
            "https://api.opensuse.org/build/home:autogits_obs_staging_bot:perl:PR:1305/_result?package=perl-Font-TTF&multibuild=1&locallink=1",
            "<resultlist state=\"abc\"><result project=\"home:autogits_obs_staging_bot:perl:PR:1305\" repository=\"openSUSE_Factory\" arch=\"x86_64\" code=\"published\" state=\"published\"><status package=\"perl-Font-TTF\" code=\"succeeded\"/></result></resultlist>",
        );
        let gitea = gitea_client(&http);
        let obs = obs_client(&http);
        let staging = act_client(Some(&obs), Some(&gitea))
            .staging(&gitea_ref())
            .unwrap();
        assert_eq!(
            staging.coordinates.project,
            "home:autogits_obs_staging_bot:perl:PR:1305"
        );
        assert_eq!(staging.coordinates.package, "perl-Font-TTF");
        assert_eq!(staging.results.state.as_deref(), Some("abc"));
        assert_eq!(staging.results.results.len(), 1);
        assert_eq!(staging.results.results[0].statuses[0].code, "succeeded");
        assert_eq!(http.get_calls().len(), 2);
    }

    #[test]
    fn staging_obs_ref_is_refused() {
        let http = FakeHttp::new();
        let obs = obs_client(&http);
        let gitea = gitea_client(&http);
        let err = act_client(Some(&obs), Some(&gitea))
            .staging(&obs_ref())
            .expect_err("an OBS ref must be refused");
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(http.get_calls().is_empty());
    }

    #[test]
    fn staging_without_obs_arm_fails_closed() {
        let http = staging_comments_http(&staging_comments_json());
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .staging(&gitea_ref())
            .expect_err("a missing OBS arm must fail closed");
        assert_eq!(err.kind(), ErrorKind::ConfigError);
        assert_eq!(http.get_calls().len(), 1);
    }

    #[test]
    fn request_review_gitea_bare_team_is_refused() {
        let http = FakeHttp::new();
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .request_review(&gitea_ref(), &["@".to_string()], None, &DryRun::new(false))
            .expect_err("a bare @ must fail fast, never reach the server");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("\"@\""));
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn cancel_obs_fails_closed() {
        let http = FakeHttp::new();
        let obs = obs_client(&http);
        let err = act_client(Some(&obs), None)
            .cancel_review_request(
                &obs_ref(),
                &["bob".to_string()],
                false,
                &[],
                &DryRun::new(false),
            )
            .expect_err("an OBS cancel must fail closed");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("no request call"));
    }

    #[test]
    fn cancel_gitea_named_cancels_one() {
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                &pending_reviews_json(),
            )
            .with_delete(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/requested_reviewers",
                "",
            );
        let gitea = gitea_client(&http);
        let cancelled = act_client(None, Some(&gitea))
            .cancel_review_request(
                &gitea_ref(),
                &["BOB".to_string()],
                false,
                &[],
                &DryRun::new(false),
            )
            .unwrap()
            .unwrap();
        assert_eq!(cancelled, vec!["bob"]);
        let calls = http.delete_json_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, r#"{"reviewers":["bob"],"team_reviewers":[]}"#);
    }

    #[test]
    fn cancel_gitea_all_cancels_users_and_teams_minus_excludes() {
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                &pending_reviews_json(),
            )
            .with_delete(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/requested_reviewers",
                "",
            );
        let gitea = gitea_client(&http);
        let cancelled = act_client(None, Some(&gitea))
            .cancel_review_request(
                &gitea_ref(),
                &[],
                true,
                &["@probe-team".to_string()],
                &DryRun::new(false),
            )
            .unwrap()
            .unwrap();
        assert_eq!(cancelled, vec!["bob"]);
        assert_eq!(
            http.delete_json_calls()[0].1,
            r#"{"reviewers":["bob"],"team_reviewers":[]}"#
        );
    }

    #[test]
    fn cancel_gitea_named_without_a_pending_request_errors() {
        let http = FakeHttp::new().with_get(
            "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
            &pending_reviews_json(),
        );
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .cancel_review_request(
                &gitea_ref(),
                &["nobody".to_string()],
                false,
                &[],
                &DryRun::new(false),
            )
            .expect_err("a reviewer with no pending request must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err
            .to_string()
            .contains("nobody has no pending review request"));
        assert!(http.delete_json_calls().is_empty());
    }

    #[test]
    fn cancel_gitea_all_with_nothing_pending_is_a_noop() {
        let http = FakeHttp::new().with_get(
            "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
            "[]",
        );
        let gitea = gitea_client(&http);
        let cancelled = act_client(None, Some(&gitea))
            .cancel_review_request(&gitea_ref(), &[], true, &[], &DryRun::new(false))
            .unwrap()
            .unwrap();
        assert!(cancelled.is_empty());
        assert!(http.delete_json_calls().is_empty());
    }

    #[test]
    fn cancel_gitea_dry_run_deletes_nothing() {
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                &pending_reviews_json(),
            )
            .with_delete(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/requested_reviewers",
                "",
            );
        let gitea = gitea_client(&http);
        let cancelled = act_client(None, Some(&gitea))
            .cancel_review_request(
                &gitea_ref(),
                &["bob".to_string()],
                false,
                &[],
                &DryRun::new(true),
            )
            .unwrap();
        assert!(cancelled.is_none());
        assert!(http.delete_json_calls().is_empty());
    }

    #[test]
    fn approve_obs_without_credentials_fails_closed() {
        let http = FakeHttp::new();
        let obs = ObsClient::with_credentials(&http, Credentials::None).unwrap();
        let err = act_client(Some(&obs), None)
            .approve(
                &obs_ref(),
                None,
                Some("Looks good."),
                None,
                &DryRun::new(false),
            )
            .expect_err("an approve without credentials must fail closed");
        assert_eq!(err.kind(), ErrorKind::ConfigError);
        assert!(err.to_string().contains("OBS username"));
    }

    #[test]
    fn approve_obs_with_bearer_token_and_no_target_fails_closed() {
        let http = FakeHttp::new();
        let obs = ObsClient::with_credentials(
            &http,
            Credentials::Bearer {
                token: "tok3n".to_string(),
            },
        )
        .unwrap();
        let err = act_client(Some(&obs), None)
            .approve(
                &obs_ref(),
                None,
                Some("Looks good."),
                None,
                &DryRun::new(false),
            )
            .expect_err("an approve with a token and no target must fail closed");
        assert_eq!(err.kind(), ErrorKind::ConfigError);
        assert!(err.to_string().contains("OBS username"));
    }

    #[test]
    fn cancel_gitea_named_twice_dedupes() {
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                &pending_reviews_json(),
            )
            .with_delete(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/requested_reviewers",
                "",
            );
        let gitea = gitea_client(&http);
        let cancelled = act_client(None, Some(&gitea))
            .cancel_review_request(
                &gitea_ref(),
                &["BOB".to_string(), "bob".to_string()],
                false,
                &[],
                &DryRun::new(false),
            )
            .unwrap()
            .unwrap();
        assert_eq!(cancelled, vec!["bob"]);
        let calls = http.delete_json_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, r#"{"reviewers":["bob"],"team_reviewers":[]}"#);
    }

    #[test]
    fn cancel_gitea_all_exclude_is_case_insensitive_and_ignores_unknown() {
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                &pending_reviews_json(),
            )
            .with_delete(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/requested_reviewers",
                "",
            );
        let gitea = gitea_client(&http);
        let cancelled = act_client(None, Some(&gitea))
            .cancel_review_request(
                &gitea_ref(),
                &[],
                true,
                &["BoB".to_string(), "unknown".to_string()],
                &DryRun::new(false),
            )
            .unwrap()
            .unwrap();
        assert_eq!(cancelled, vec!["@probe-team"]);
        assert_eq!(
            http.delete_json_calls()[0].1,
            r#"{"reviewers":[],"team_reviewers":["probe-team"]}"#
        );
    }

    #[test]
    fn cancel_gitea_all_exclude_bare_team_name_excludes_the_team() {
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                &pending_reviews_json(),
            )
            .with_delete(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/requested_reviewers",
                "",
            );
        let gitea = gitea_client(&http);
        let cancelled = act_client(None, Some(&gitea))
            .cancel_review_request(
                &gitea_ref(),
                &[],
                true,
                &["probe-team".to_string()],
                &DryRun::new(false),
            )
            .unwrap()
            .unwrap();
        assert_eq!(cancelled, vec!["bob"]);
        assert_eq!(
            http.delete_json_calls()[0].1,
            r#"{"reviewers":["bob"],"team_reviewers":[]}"#
        );
    }

    #[test]
    fn request_review_gitea_asks_users_and_teams() {
        let http = FakeHttp::new().with_post(
            "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/requested_reviewers",
            "[]",
        );
        let gitea = gitea_client(&http);
        let outcome = act_client(None, Some(&gitea))
            .request_review(
                &gitea_ref(),
                &["bob".to_string(), "@probe-team".to_string()],
                None,
                &DryRun::new(false),
            )
            .unwrap()
            .unwrap();
        assert_eq!(outcome.requested, vec!["bob", "@probe-team"]);
        assert!(outcome.skipped.is_empty());
        let calls = http.post_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].1,
            r#"{"reviewers":["bob"],"team_reviewers":["probe-team"]}"#
        );
    }

    #[test]
    fn request_review_gitea_comment_is_refused() {
        let http = FakeHttp::new();
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .request_review(
                &gitea_ref(),
                &["bob".to_string()],
                Some("please review"),
                &DryRun::new(false),
            )
            .expect_err("a comment on a Gitea ask must fail");
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn request_review_gitea_empty_is_refused() {
        let http = FakeHttp::new();
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .request_review(&gitea_ref(), &[], None, &DryRun::new(false))
            .expect_err("an empty Gitea ask must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn request_review_gitea_dry_run_posts_nothing() {
        let http = FakeHttp::new().with_post(
            "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/requested_reviewers",
            "[]",
        );
        let gitea = gitea_client(&http);
        let requested = act_client(None, Some(&gitea))
            .request_review(&gitea_ref(), &["bob".to_string()], None, &DryRun::new(true))
            .unwrap();
        assert!(requested.is_none());
        assert!(http.post_calls().is_empty());
    }

    /// A request XML carrying the given `<review>` elements: the
    /// pending-review read-back for the OBS request-review tests.
    fn request_xml_with_reviews(reviews: &str) -> String {
        format!(
            r#"<request creator="creator" id="1398977">
  <action type="submit">
    <source package="abc" project="xyz" />
  </action>
  <state name="review" when="2010-12-27T01:36:29" who="abc" />
  {reviews}
</request>"#
        )
    }

    /// One user review element in the given state.
    fn user_review(login: &str, state: &str) -> String {
        format!(
            r#"<review by_user="{login}" state="{state}" when="2010-12-28T00:11:22" who="abc"><comment>please review</comment></review>"#
        )
    }

    #[test]
    fn request_review_obs_asks_each_user_with_the_reason() {
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/request/1398977?withhistory=1",
                &request_xml_with_reviews(""),
            )
            .with_post(
                "https://api.opensuse.org/request/1398977?cmd=addreview&by_user=bob",
                r#"<status code="ok" />"#,
            )
            .with_post(
                "https://api.opensuse.org/request/1398977?cmd=addreview&by_user=carol",
                r#"<status code="ok" />"#,
            );
        let obs = obs_client(&http);
        let outcome = act_client(Some(&obs), None)
            .request_review(
                &obs_ref(),
                &["bob".to_string(), "carol".to_string()],
                Some("please review"),
                &DryRun::new(false),
            )
            .unwrap()
            .unwrap();
        assert_eq!(outcome.requested, vec!["bob", "carol"]);
        assert!(outcome.skipped.is_empty());
        let calls = http.post_calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].1, "please review");
        assert_eq!(calls[1].1, "please review");
    }

    #[test]
    fn request_review_obs_dedupes_a_repeated_reviewer() {
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/request/1398977?withhistory=1",
                &request_xml_with_reviews(""),
            )
            .with_post(
                "https://api.opensuse.org/request/1398977?cmd=addreview&by_user=bob",
                r#"<status code="ok" />"#,
            );
        let obs = obs_client(&http);
        let outcome = act_client(Some(&obs), None)
            .request_review(
                &obs_ref(),
                &["bob".to_string(), "bob".to_string()],
                Some("please review"),
                &DryRun::new(false),
            )
            .unwrap()
            .unwrap();
        assert_eq!(outcome.requested, vec!["bob"]);
        assert!(outcome.skipped.is_empty());
        assert_eq!(http.post_calls().len(), 1);
    }

    #[test]
    fn request_review_obs_skips_a_reviewer_with_a_pending_review() {
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/request/1398977?withhistory=1",
                &request_xml_with_reviews(&user_review("bob", "new")),
            )
            .with_post(
                "https://api.opensuse.org/request/1398977?cmd=addreview&by_user=carol",
                r#"<status code="ok" />"#,
            );
        let obs = obs_client(&http);
        let outcome = act_client(Some(&obs), None)
            .request_review(
                &obs_ref(),
                &["bob".to_string(), "carol".to_string()],
                Some("please review"),
                &DryRun::new(false),
            )
            .unwrap()
            .unwrap();
        assert_eq!(outcome.requested, vec!["carol"]);
        assert_eq!(outcome.skipped, vec!["bob"]);
        let calls = http.post_calls();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].0.contains("by_user=carol"));
    }

    #[test]
    fn request_review_obs_all_pending_is_refused() {
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/request/1398977?withhistory=1",
            &request_xml_with_reviews(&user_review("bob", "new")),
        );
        let obs = obs_client(&http);
        let err = act_client(Some(&obs), None)
            .request_review(
                &obs_ref(),
                &["bob".to_string()],
                Some("please review"),
                &DryRun::new(false),
            )
            .expect_err("an already-pending reviewer must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("already has a pending review"));
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn request_review_obs_reask_after_an_accepted_review_is_allowed() {
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/request/1398977?withhistory=1",
                &request_xml_with_reviews(&user_review("bob", "accepted")),
            )
            .with_post(
                "https://api.opensuse.org/request/1398977?cmd=addreview&by_user=bob",
                r#"<status code="ok" />"#,
            );
        let obs = obs_client(&http);
        let outcome = act_client(Some(&obs), None)
            .request_review(
                &obs_ref(),
                &["bob".to_string()],
                Some("please review"),
                &DryRun::new(false),
            )
            .unwrap()
            .unwrap();
        assert_eq!(outcome.requested, vec!["bob"]);
        assert!(outcome.skipped.is_empty());
        assert_eq!(http.post_calls().len(), 1);
    }

    #[test]
    fn request_review_obs_team_is_refused() {
        let http = FakeHttp::new();
        let obs = obs_client(&http);
        let err = act_client(Some(&obs), None)
            .request_review(
                &obs_ref(),
                &["@probe-team".to_string()],
                Some("please review"),
                &DryRun::new(false),
            )
            .expect_err("a team ask on OBS must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("request add-review --group"));
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn request_review_obs_empty_reason_is_refused() {
        // Missing, empty, whitespace-only, and zero-width-only
        // reasons are all refused: a reason that says nothing is
        // not a reason.
        for comment in [
            None,
            Some(""),
            Some(" "),
            Some("\u{200b}"),
            Some("\u{feff}"),
        ] {
            let http = FakeHttp::new();
            let obs = obs_client(&http);
            let err = act_client(Some(&obs), None)
                .request_review(
                    &obs_ref(),
                    &["bob".to_string()],
                    comment,
                    &DryRun::new(false),
                )
                .expect_err("an OBS ask without a reason must fail");
            assert_eq!(err.kind(), ErrorKind::InvalidInput);
            assert!(http.post_calls().is_empty());
        }
    }

    #[test]
    fn request_review_obs_accepts_a_padded_reason_and_sends_it_verbatim() {
        // A padded legitimate reason is accepted through the OBS arm,
        // and it reaches the server verbatim: the OBS arm hands the
        // reason to add_review, which posts it as the body unchanged.
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/request/1398977?withhistory=1",
                &request_xml_with_reviews(""),
            )
            .with_post(
                "https://api.opensuse.org/request/1398977?cmd=addreview&by_user=bob",
                r#"<status code="ok" />"#,
            );
        let obs = obs_client(&http);
        let outcome = act_client(Some(&obs), None)
            .request_review(
                &obs_ref(),
                &["bob".to_string()],
                Some("  looks good  "),
                &DryRun::new(false),
            )
            .unwrap()
            .unwrap();
        assert_eq!(outcome.requested, vec!["bob"]);
        let calls = http.post_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, "  looks good  ");
    }

    #[test]
    fn request_review_obs_dry_run_posts_nothing() {
        let http = FakeHttp::new().with_post(
            "https://api.opensuse.org/request/1398977?cmd=addreview&by_user=bob",
            r#"<status code="ok" />"#,
        );
        let obs = obs_client(&http);
        let requested = act_client(Some(&obs), None)
            .request_review(
                &obs_ref(),
                &["bob".to_string()],
                Some("please review"),
                &DryRun::new(true),
            )
            .unwrap();
        assert!(requested.is_none());
        assert!(http.post_calls().is_empty());
    }

    // --- Pull-request-level act tests ---

    /// REQUEST_XML with the state element's name replaced: the
    /// re-read after a level act answers the state the act moved
    /// the request to.
    fn request_xml_with_state(state: &str) -> String {
        REQUEST_XML.replace("name=\"review\"", &format!("name=\"{state}\""))
    }

    /// PR_JSON with the state and merged flag replaced: the
    /// re-read after a level act answers the state the act moved
    /// the pull request to.
    fn pr_json_with_state(state: &str, merged: bool) -> String {
        PR_JSON
            .replace("\"state\": \"open\"", &format!("\"state\": \"{state}\""))
            .replace("\"merged\": false", &format!("\"merged\": {merged}"))
    }

    #[test]
    fn merge_obs_accepts_and_re_reads_merged() {
        let http = FakeHttp::new()
            .with_post(
                "https://api.opensuse.org/request/1398977?cmd=changestate&newstate=accepted",
                "<status code=\"ok\" />",
            )
            .with_get(
                "https://api.opensuse.org/request/1398977?withhistory=1",
                &request_xml_with_state("accepted"),
            );
        let obs = obs_client(&http);
        let outcome = act_client(Some(&obs), None)
            .merge(
                &obs_ref(),
                Some("Merging."),
                None,
                false,
                &DryRun::new(false),
            )
            .unwrap();
        assert_eq!(outcome.status, Some(PullRequestStatus::Merged));
        assert_eq!(outcome.reread_error, None);
        let calls = http.post_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, "Merging.");
        assert!(calls[0].2);
        assert_eq!(
            http.get_calls()
                .iter()
                .map(|(url, _)| url.as_str())
                .collect::<Vec<_>>(),
            vec!["https://api.opensuse.org/request/1398977?withhistory=1"]
        );
    }

    #[test]
    fn merge_gitea_reread_reviews_failure_is_folded_into_the_outcome() {
        // The merge landed, the pull request re-reads, but the
        // reviews read fails — no canned reviews response: the
        // merge still succeeds, with the re-read failure folded
        // into the outcome instead of reported as the merge
        // failing. The post-merge reviews failure the Gitea
        // merge used to surface as a failed merge.
        let http = FakeHttp::new()
            .with_post(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/merge",
                "",
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                &pr_json_with_state("closed", true),
            );
        let gitea = gitea_client(&http);
        let outcome = act_client(None, Some(&gitea))
            .merge(&gitea_ref(), None, None, false, &DryRun::new(false))
            .unwrap();
        assert!(outcome.status.is_none());
        let err = outcome
            .reread_error
            .expect("the re-read failure is folded in");
        assert!(
            err.contains("pulls/122/reviews"),
            "the folded error must name the failing reviews read; got {err}"
        );
        assert_eq!(http.post_calls().len(), 1);
    }

    #[test]
    fn merge_obs_with_force_posts_force() {
        let http = FakeHttp::new()
            .with_post(
                "https://api.opensuse.org/request/1398977?cmd=changestate&newstate=accepted&force=1",
                "<status code=\"ok\" />",
            )
            .with_get(
                "https://api.opensuse.org/request/1398977?withhistory=1",
                &request_xml_with_state("accepted"),
            );
        let obs = obs_client(&http);
        let outcome = act_client(Some(&obs), None)
            .merge(&obs_ref(), None, None, true, &DryRun::new(false))
            .unwrap();
        assert_eq!(outcome.status, Some(PullRequestStatus::Merged));
        assert_eq!(outcome.reread_error, None);
        assert_eq!(http.post_calls().len(), 1);
    }

    #[test]
    fn merge_obs_with_a_method_is_refused() {
        let http = FakeHttp::new();
        let obs = obs_client(&http);
        let err = act_client(Some(&obs), None)
            .merge(
                &obs_ref(),
                None,
                Some(GiteaMergeMethod::Squash),
                false,
                &DryRun::new(false),
            )
            .expect_err("a merge method on an OBS ref must fail");
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(err.to_string().contains("--method squash"));
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn merge_obs_dry_run_posts_nothing() {
        let http = FakeHttp::new().with_post(
            "https://api.opensuse.org/request/1398977?cmd=changestate&newstate=accepted",
            "<status code=\"ok\" />",
        );
        let obs = obs_client(&http);
        let dry = DryRun::new(true);
        let outcome = act_client(Some(&obs), None)
            .merge(&obs_ref(), Some("Merging."), None, false, &dry)
            .unwrap();
        assert!(outcome.status.is_none());
        assert!(outcome.reread_error.is_none());
        assert!(http.post_calls().is_empty());
        assert_eq!(dry.plan().len(), 1);
        assert!(dry.plan()[0].contains("to accepted"));
    }

    #[test]
    fn merge_gitea_posts_the_method_and_re_reads_merged() {
        let http = FakeHttp::new()
            .with_post(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/merge",
                "",
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                &pr_json_with_state("closed", true),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                REVIEWS_JSON,
            );
        let gitea = gitea_client(&http);
        let outcome = act_client(None, Some(&gitea))
            .merge(
                &gitea_ref(),
                Some("Merging."),
                Some(GiteaMergeMethod::Squash),
                false,
                &DryRun::new(false),
            )
            .unwrap();
        assert_eq!(outcome.status, Some(PullRequestStatus::Merged));
        assert_eq!(outcome.reread_error, None);
        let calls = http.post_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].1,
            r#"{"Do":"squash","MergeMessageField":"Merging."}"#
        );
        assert!(calls[0].2);
        assert_eq!(
            http.get_calls()
                .iter()
                .map(|(url, _)| url.as_str())
                .collect::<Vec<_>>(),
            vec![
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
            ]
        );
    }

    #[test]
    fn merge_gitea_with_force_is_refused() {
        let http = FakeHttp::new();
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .merge(&gitea_ref(), None, None, true, &DryRun::new(false))
            .expect_err("force on a Gitea ref must fail");
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(err.to_string().contains("--force"));
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn merge_gitea_dry_run_posts_nothing() {
        let http = FakeHttp::new().with_post(
            "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/merge",
            "",
        );
        let gitea = gitea_client(&http);
        let dry = DryRun::new(true);
        let outcome = act_client(None, Some(&gitea))
            .merge(&gitea_ref(), None, None, false, &dry)
            .unwrap();
        assert!(outcome.status.is_none());
        assert!(outcome.reread_error.is_none());
        assert!(http.post_calls().is_empty());
        assert_eq!(dry.plan().len(), 1);
        assert!(dry.plan()[0].contains("merge pull request openSUSE/geectl#122"));
    }

    #[test]
    fn decline_obs_declines_and_re_reads_declined() {
        let http = FakeHttp::new()
            .with_post(
                "https://api.opensuse.org/request/1398977?cmd=changestate&newstate=declined",
                "<status code=\"ok\" />",
            )
            .with_get(
                "https://api.opensuse.org/request/1398977?withhistory=1",
                &request_xml_with_state("declined"),
            );
        let obs = obs_client(&http);
        let outcome = act_client(Some(&obs), None)
            .decline(&obs_ref(), Some("Not now."), &DryRun::new(false))
            .unwrap();
        assert_eq!(outcome.status, Some(PullRequestStatus::Declined));
        assert_eq!(outcome.reread_error, None);
        assert_eq!(http.post_calls()[0].1, "Not now.");
        assert_eq!(
            http.get_calls()
                .iter()
                .map(|(url, _)| url.as_str())
                .collect::<Vec<_>>(),
            vec!["https://api.opensuse.org/request/1398977?withhistory=1"]
        );
    }

    #[test]
    fn decline_obs_reread_failure_is_folded_into_the_outcome() {
        // The decline landed, but the re-read GET fails: the
        // decline still succeeds, with the re-read failure
        // folded into the outcome instead of reported as the
        // decline failing.
        let http = FakeHttp::new()
            .with_post(
                "https://api.opensuse.org/request/1398977?cmd=changestate&newstate=declined",
                "<status code=\"ok\" />",
            )
            .with_get_error(
                "https://api.opensuse.org/request/1398977?withhistory=1",
                ErrorKind::NetworkError,
            );
        let obs = obs_client(&http);
        let outcome = act_client(Some(&obs), None)
            .decline(&obs_ref(), Some("Not now."), &DryRun::new(false))
            .unwrap();
        assert!(outcome.status.is_none());
        assert!(outcome.reread_error.is_some());
        assert_eq!(http.post_calls().len(), 1);
    }

    #[test]
    fn decline_gitea_closes_then_comments_and_re_reads_closed() {
        let http = FakeHttp::new()
            .with_post(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/issues/122/comments",
                r#"{"id": 7, "user": {"login": "plusky"}, "body": "Declined: Not now.", "created_at": "2026-11-22T19:52:58Z"}"#,
            )
            .with_patch(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/issues/122",
                &issue_json(122, "closed", false, "scarabeusiv"),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                &pr_json_with_state("closed", false),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                REVIEWS_JSON,
            );
        let gitea = gitea_client(&http);
        let outcome = act_client(None, Some(&gitea))
            .decline(&gitea_ref(), Some("Not now."), &DryRun::new(false))
            .unwrap();
        assert_eq!(outcome.status, Some(PullRequestStatus::Closed));
        assert_eq!(outcome.reread_error, None);
        let posts = http.post_calls();
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0].1, r#"{"body":"Declined: Not now."}"#);
        let patches = http.patch_calls();
        assert_eq!(patches.len(), 1);
        assert_eq!(patches[0].1, r#"{"state":"closed"}"#);
        assert!(patches[0].2);
        assert_eq!(
            http.mutation_calls(),
            vec![
                (
                    "PATCH".to_string(),
                    "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/issues/122".to_string()
                ),
                (
                    "POST".to_string(),
                    "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/issues/122/comments"
                        .to_string()
                ),
            ]
        );
        assert_eq!(
            http.get_calls()
                .iter()
                .map(|(url, _)| url.as_str())
                .collect::<Vec<_>>(),
            vec![
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
            ]
        );
    }

    #[test]
    fn decline_gitea_whitespace_only_comment_posts_the_bare_outcome() {
        // A comment of only whitespace says nothing: the close
        // posts `Declined.` rather than `Declined: ` with
        // trailing spaces.
        let http = FakeHttp::new()
            .with_post(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/issues/122/comments",
                r#"{"id": 7, "user": {"login": "plusky"}, "body": "Declined.", "created_at": "2026-11-22T19:52:58Z"}"#,
            )
            .with_patch(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/issues/122",
                &issue_json(122, "closed", false, "scarabeusiv"),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                &pr_json_with_state("closed", false),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                REVIEWS_JSON,
            );
        let gitea = gitea_client(&http);
        let outcome = act_client(None, Some(&gitea))
            .decline(&gitea_ref(), Some("   "), &DryRun::new(false))
            .unwrap();
        assert_eq!(outcome.status, Some(PullRequestStatus::Closed));
        let posts = http.post_calls();
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0].1, r#"{"body":"Declined."}"#);
    }

    #[test]
    fn withdraw_gitea_whitespace_only_comment_posts_the_bare_outcome() {
        // A comment of only whitespace says nothing: the close
        // posts `Withdrawn.` rather than `Withdrawn: ` with
        // trailing spaces — the same trim as the decline path.
        let http = FakeHttp::new()
            .with_post(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/issues/122/comments",
                r#"{"id": 7, "user": {"login": "plusky"}, "body": "Withdrawn.", "created_at": "2026-11-22T19:52:58Z"}"#,
            )
            .with_patch(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/issues/122",
                &issue_json(122, "closed", false, "scarabeusiv"),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                &pr_json_with_state("closed", false),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                REVIEWS_JSON,
            );
        let gitea = gitea_client(&http);
        let outcome = act_client(None, Some(&gitea))
            .withdraw(&gitea_ref(), Some("   "), &DryRun::new(false))
            .unwrap();
        assert_eq!(outcome.status, Some(PullRequestStatus::Closed));
        let posts = http.post_calls();
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0].1, r#"{"body":"Withdrawn."}"#);
    }

    #[test]
    fn decline_gitea_close_failure_posts_no_comment() {
        // The close runs first: with no canned PATCH response the
        // close fails, the decline fails, and no outcome comment
        // is posted — a failed close leaves no false outcome on
        // the open pull request, and a retry posts it once.
        let http = FakeHttp::new().with_post(
            "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/issues/122/comments",
            r#"{"id": 7, "user": {"login": "plusky"}, "body": "Declined: Not now.", "created_at": "2026-11-22T19:52:58Z"}"#,
        );
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .decline(&gitea_ref(), Some("Not now."), &DryRun::new(false))
            .expect_err("a failed close must fail the decline");
        assert!(
            err.to_string().contains("no canned PATCH response"),
            "{err}"
        );
        // No outcome comment is posted, and nothing is re-read:
        // the close PATCH was attempted once and failed.
        assert!(http.post_calls().is_empty());
        assert_eq!(http.patch_calls().len(), 1);
        assert_eq!(
            http.patch_calls()[0].0,
            "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/issues/122"
        );
        assert_eq!(http.patch_calls()[0].1, r#"{"state":"closed"}"#);
        assert!(http.get_calls().is_empty());
    }

    #[test]
    fn decline_gitea_without_a_comment_closes_then_posts_the_outcome() {
        let http = FakeHttp::new()
            .with_post(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/issues/122/comments",
                r#"{"id": 7, "user": {"login": "plusky"}, "body": "Declined.", "created_at": "2026-11-22T19:52:58Z"}"#,
            )
            .with_patch(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/issues/122",
                &issue_json(122, "closed", false, "scarabeusiv"),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                &pr_json_with_state("closed", false),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                REVIEWS_JSON,
            );
        let gitea = gitea_client(&http);
        let outcome = act_client(None, Some(&gitea))
            .decline(&gitea_ref(), None, &DryRun::new(false))
            .unwrap();
        assert_eq!(outcome.status, Some(PullRequestStatus::Closed));
        assert_eq!(outcome.reread_error, None);
        let posts = http.post_calls();
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0].1, r#"{"body":"Declined."}"#);
        assert_eq!(http.patch_calls().len(), 1);
    }

    #[test]
    fn decline_gitea_dry_run_posts_and_patches_nothing() {
        let http = FakeHttp::new()
            .with_post(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/issues/122/comments",
                r#"{"id": 7, "user": {"login": "plusky"}, "body": "Declined: Not now.", "created_at": "2026-11-22T19:52:58Z"}"#,
            )
            .with_patch(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/issues/122",
                &issue_json(122, "closed", false, "scarabeusiv"),
            );
        let gitea = gitea_client(&http);
        let dry = DryRun::new(true);
        let outcome = act_client(None, Some(&gitea))
            .decline(&gitea_ref(), Some("Not now."), &dry)
            .unwrap();
        assert!(outcome.status.is_none());
        assert!(outcome.reread_error.is_none());
        assert!(http.post_calls().is_empty());
        assert!(http.patch_calls().is_empty());
        assert_eq!(dry.plan().len(), 2);
        assert!(dry.plan()[0].contains("close pull request openSUSE/geectl#122"));
        assert!(dry.plan()[1].contains("comment on pull request openSUSE/geectl#122"));
    }

    #[test]
    fn withdraw_obs_revokes_and_re_reads_withdrawn() {
        let http = FakeHttp::new()
            .with_post(
                "https://api.opensuse.org/request/1398977?cmd=changestate&newstate=revoked",
                "<status code=\"ok\" />",
            )
            .with_get(
                "https://api.opensuse.org/request/1398977?withhistory=1",
                &request_xml_with_state("revoked"),
            );
        let obs = obs_client(&http);
        let outcome = act_client(Some(&obs), None)
            .withdraw(&obs_ref(), Some("Withdrawing."), &DryRun::new(false))
            .unwrap();
        assert_eq!(outcome.status, Some(PullRequestStatus::Withdrawn));
        assert_eq!(outcome.reread_error, None);
        assert_eq!(http.post_calls()[0].1, "Withdrawing.");
        assert_eq!(
            http.get_calls()
                .iter()
                .map(|(url, _)| url.as_str())
                .collect::<Vec<_>>(),
            vec!["https://api.opensuse.org/request/1398977?withhistory=1"]
        );
    }

    #[test]
    fn withdraw_gitea_closes_then_posts_the_outcome_and_re_reads_closed() {
        let http = FakeHttp::new()
            .with_post(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/issues/122/comments",
                r#"{"id": 7, "user": {"login": "plusky"}, "body": "Withdrawn.", "created_at": "2026-11-22T19:52:58Z"}"#,
            )
            .with_patch(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/issues/122",
                &issue_json(122, "closed", false, "scarabeusiv"),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                &pr_json_with_state("closed", false),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                REVIEWS_JSON,
            );
        let gitea = gitea_client(&http);
        let outcome = act_client(None, Some(&gitea))
            .withdraw(&gitea_ref(), None, &DryRun::new(false))
            .unwrap();
        assert_eq!(outcome.status, Some(PullRequestStatus::Closed));
        assert_eq!(outcome.reread_error, None);
        let posts = http.post_calls();
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0].1, r#"{"body":"Withdrawn."}"#);
        assert_eq!(http.patch_calls().len(), 1);
        assert_eq!(
            http.get_calls()
                .iter()
                .map(|(url, _)| url.as_str())
                .collect::<Vec<_>>(),
            vec![
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
            ]
        );
    }

    #[test]
    fn reopen_obs_changes_state_to_new_and_re_reads_open() {
        let http = FakeHttp::new()
            .with_post(
                "https://api.opensuse.org/request/1398977?cmd=changestate&newstate=new",
                "<status code=\"ok\" />",
            )
            .with_get(
                "https://api.opensuse.org/request/1398977?withhistory=1",
                &request_xml_with_state("new"),
            );
        let obs = obs_client(&http);
        let outcome = act_client(Some(&obs), None)
            .reopen(&obs_ref(), &DryRun::new(false))
            .unwrap();
        assert_eq!(outcome.status, Some(PullRequestStatus::Open));
        assert_eq!(outcome.reread_error, None);
        assert_eq!(http.post_calls()[0].1, "");
        assert_eq!(
            http.get_calls()
                .iter()
                .map(|(url, _)| url.as_str())
                .collect::<Vec<_>>(),
            vec!["https://api.opensuse.org/request/1398977?withhistory=1"]
        );
    }

    #[test]
    fn reopen_gitea_patches_open_and_re_reads_open() {
        let http = FakeHttp::new()
            .with_patch(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/issues/122",
                &issue_json(122, "open", false, "scarabeusiv"),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                PR_JSON,
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                REVIEWS_JSON,
            );
        let gitea = gitea_client(&http);
        let outcome = act_client(None, Some(&gitea))
            .reopen(&gitea_ref(), &DryRun::new(false))
            .unwrap();
        assert_eq!(outcome.status, Some(PullRequestStatus::Open));
        assert_eq!(outcome.reread_error, None);
        let patches = http.patch_calls();
        assert_eq!(patches.len(), 1);
        assert_eq!(patches[0].1, r#"{"state":"open"}"#);
        assert_eq!(
            http.get_calls()
                .iter()
                .map(|(url, _)| url.as_str())
                .collect::<Vec<_>>(),
            vec![
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
            ]
        );
    }

    #[test]
    fn decline_gitea_comment_failure_after_close_names_the_landed_close() {
        // The close runs first and lands, then the outcome
        // comment fails: the decline fails with an error naming
        // the landed close, so the caller knows the pull request
        // is closed and the comment is the only thing missing.
        let http = FakeHttp::new()
            .with_post_error(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/issues/122/comments",
                ErrorKind::ServerError,
            )
            .with_patch(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/issues/122",
                &issue_json(122, "closed", false, "scarabeusiv"),
            );
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .decline(&gitea_ref(), Some("Not now."), &DryRun::new(false))
            .expect_err("a failing outcome comment after the close must fail the decline");
        assert_eq!(err.kind(), ErrorKind::ServerError);
        assert!(
            err.to_string().contains(
                "closed pull request openSUSE/geectl#122, but posting the outcome comment failed"
            ),
            "{err}"
        );
        assert_eq!(http.patch_calls().len(), 1);
        assert_eq!(http.post_calls().len(), 1);
    }

    #[test]
    fn decline_gitea_close_failure_posts_nothing() {
        // The close runs first and fails, so no outcome comment
        // is posted: a failed close leaves no false outcome on
        // the open pull request.
        let http = FakeHttp::new()
            .with_post(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/issues/122/comments",
                r#"{"id": 7, "user": {"login": "plusky"}, "body": "Declined: Not now.", "created_at": "2026-11-22T19:52:58Z"}"#,
            )
            .with_patch_error(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/issues/122",
                ErrorKind::ServerError,
            );
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .decline(&gitea_ref(), Some("Not now."), &DryRun::new(false))
            .expect_err("a failing close must fail the decline");
        assert_eq!(err.kind(), ErrorKind::ServerError);
        assert!(http.post_calls().is_empty());
        assert_eq!(http.patch_calls().len(), 1);
    }

    #[test]
    fn merge_gitea_post_error_propagates() {
        let http = FakeHttp::new().with_post_error(
            "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/merge",
            ErrorKind::ServerError,
        );
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .merge(&gitea_ref(), None, None, false, &DryRun::new(false))
            .expect_err("a failing merge POST must fail the merge");
        assert_eq!(err.kind(), ErrorKind::ServerError);
        assert!(http.get_calls().is_empty());
    }

    fn sr_payload() -> SrPayload {
        SrPayload::new(
            "home:scarabeus_iv",
            "foo",
            "devel:languages:python",
            "foo",
            "Update foo to 2.0",
            "- Update to version 2.0.\n",
            &[],
        )
        .unwrap()
    }

    fn pr_options() -> PrCreateOptions {
        PrCreateOptions::new("feature", "main", "Add feature").unwrap()
    }

    #[test]
    fn submit_obs_dry_run_files_nothing() {
        let http = FakeHttp::new().with_get("https://api.opensuse.org/source/openSUSE:Factory/foo/_meta", "<package name=\"foo\" project=\"openSUSE:Factory\"><devel project=\"devel:languages:python\" package=\"foo\"/></package>");
        let obs = obs_client(&http);
        let submitted = act_client(Some(&obs), None)
            .submit(&SubmitTarget::Obs(sr_payload()), &[], &DryRun::new(true))
            .unwrap();
        assert!(submitted.is_none());
        // The devel-target check read the Factory meta; nothing was
        // filed: no open-request search and no POST.
        assert_eq!(
            http.get_calls(),
            vec![(
                "https://api.opensuse.org/source/openSUSE:Factory/foo/_meta".to_string(),
                true
            )]
        );
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn submit_obs_live_returns_the_handle_and_the_superseded() {
        let http = FakeHttp::new();
        let obs = obs_client(&http);
        let search_url = obs
            .search_url_for_target("home:scarabeus_iv", "foo", "devel:languages:python", "foo")
            .unwrap();
        let http = with_filing_spec_versions(
            FakeHttp::new(),
            "home:scarabeus_iv",
            "foo",
            "2.0",
            "devel:languages:python",
            "foo",
            "1.0",
        )
        .with_get("https://api.opensuse.org/source/openSUSE:Factory/foo/_meta", "<package name=\"foo\" project=\"openSUSE:Factory\"><devel project=\"devel:languages:python\" package=\"foo\"/></package>")
        .with_get(
                &search_url,
                "<collection matches=\"1\"><request id=\"1398492\" creator=\"scarabeus_iv\"><action type=\"submit\"><source project=\"home:scarabeus_iv\" package=\"foo\" /><target project=\"devel:languages:python\" package=\"foo\" /></action><state name=\"new\" /></request></collection>",
            )
            .with_post(
                "https://api.opensuse.org/request?cmd=create",
                "<request id=\"1400001\" creator=\"scarabeus_iv\"></request>",
            )
            .with_post(
                "https://api.opensuse.org/request/1398492?cmd=changestate&newstate=superseded&superseded_by=1400001",
                "<status code=\"ok\" />",
            );
        let obs = obs_client(&http);
        let submitted = act_client(Some(&obs), None)
            .submit(&SubmitTarget::Obs(sr_payload()), &[], &DryRun::new(false))
            .unwrap()
            .unwrap();
        assert_eq!(submitted.reference, PullRequestRef::Obs(1400001));
        assert_eq!(submitted.superseded, vec![PullRequestRef::Obs(1398492)]);
    }

    #[test]
    fn submit_gitea_live_returns_the_handle() {
        let http = FakeHttp::new().with_post(
            "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls",
            PR_JSON,
        );
        let gitea = gitea_client(&http);
        let submitted = act_client(None, Some(&gitea))
            .submit(
                &SubmitTarget::Gitea {
                    owner: "openSUSE".to_string(),
                    repo: "geectl".to_string(),
                    options: pr_options(),
                },
                &[],
                &DryRun::new(false),
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            submitted.reference,
            PullRequestRef::Gitea {
                owner: "openSUSE".to_string(),
                repo: "geectl".to_string(),
                number: 122,
            }
        );
        assert!(submitted.superseded.is_empty());
        assert_eq!(
            http.post_calls()[0].1,
            r#"{"head":"feature","base":"main","title":"Add feature","draft":false}"#
        );
    }

    #[test]
    fn submit_gitea_dry_run_files_nothing() {
        let http = FakeHttp::new().with_post(
            "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls",
            PR_JSON,
        );
        let gitea = gitea_client(&http);
        let submitted = act_client(None, Some(&gitea))
            .submit(
                &SubmitTarget::Gitea {
                    owner: "openSUSE".to_string(),
                    repo: "geectl".to_string(),
                    options: pr_options(),
                },
                &[],
                &DryRun::new(true),
            )
            .unwrap();
        assert!(submitted.is_none());
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn submit_without_its_arm_fails_closed() {
        let http = FakeHttp::new();
        let obs = obs_client(&http);
        let err = act_client(Some(&obs), None)
            .submit(
                &SubmitTarget::Gitea {
                    owner: "openSUSE".to_string(),
                    repo: "geectl".to_string(),
                    options: pr_options(),
                },
                &[],
                &DryRun::new(false),
            )
            .expect_err("a Gitea submit without a Gitea arm must fail");
        assert_eq!(err.kind(), ErrorKind::ConfigError);
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .submit(&SubmitTarget::Obs(sr_payload()), &[], &DryRun::new(false))
            .expect_err("an OBS submit without an OBS arm must fail");
        assert_eq!(err.kind(), ErrorKind::ConfigError);
    }

    fn incident_payload() -> MaintenanceIncidentPayload {
        MaintenanceIncidentPayload::new(
            "home:alice:branches:OBS_Maintained:foo",
            &["foo"],
            "openSUSE:Maintenance",
            "Maintenance incident for foo",
        )
        .expect("test incident payload")
    }

    /// The dedup search URL the incident filing reads, built from
    /// the same match expression the client builds.
    fn incident_search_url() -> String {
        let match_expr = "(state/@name='new' or state/@name='review') and action/@type='maintenance_incident' and action[source/@package='foo' and target/@project='openSUSE:Maintenance']";
        crate::url::build_url(
            "https://api.opensuse.org",
            &["search", "request"],
            &[("match", match_expr)],
        )
    }

    #[test]
    fn submit_maintenance_obs_dry_run_files_nothing() {
        let http = FakeHttp::new();
        let obs = obs_client(&http);
        let submitted = act_client(Some(&obs), None)
            .submit_maintenance(
                &MaintenanceTarget::Obs(incident_payload()),
                &DryRun::new(true),
            )
            .unwrap();
        assert!(submitted.is_none());
        assert!(http.get_calls().is_empty());
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn submit_maintenance_obs_live_returns_the_handle_and_the_superseded() {
        // An open incident from the authenticated user is superseded
        // with the new one, like the OBS incident filing: file
        // first, then supersede.
        let search_url = incident_search_url();
        let http = FakeHttp::new()
            .with_get(
                &search_url,
                "<collection matches=\"1\"><request id=\"1399001\" creator=\"scarabeus_iv\"><action type=\"maintenance_incident\"><source project=\"home:alice:branches:OBS_Maintained:foo\" package=\"foo\" /><target project=\"openSUSE:Maintenance\" /></action><state name=\"new\" /></request></collection>",
            )
            .with_post(
                "https://api.opensuse.org/request?cmd=create&addrevision=1",
                "<request id=\"1400001\" creator=\"scarabeus_iv\"></request>",
            )
            .with_post(
                "https://api.opensuse.org/request/1399001?cmd=changestate&newstate=superseded&superseded_by=1400001",
                "<status code=\"ok\" />",
            );
        let obs = obs_client(&http);
        let submitted = act_client(Some(&obs), None)
            .submit_maintenance(
                &MaintenanceTarget::Obs(incident_payload()),
                &DryRun::new(false),
            )
            .unwrap()
            .unwrap();
        assert_eq!(submitted.reference, PullRequestRef::Obs(1400001));
        assert_eq!(submitted.superseded, vec![PullRequestRef::Obs(1399001)]);
        assert!(submitted.provenance.is_none());
        assert!(submitted.freshness.is_none());
    }

    #[test]
    fn submit_maintenance_gitea_live_returns_the_handle() {
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/branches/main",
                &branch_json(
                    "main",
                    "e490820bfabf010f5f267335067a52757aca72af2f62b02e38dad0d43a50f7aa",
                ),
            )
            .with_post(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls",
                PR_JSON,
            );
        let gitea = gitea_client(&http);
        let submitted = act_client(None, Some(&gitea))
            .submit_maintenance(
                &MaintenanceTarget::Gitea {
                    owner: "openSUSE".to_string(),
                    repo: "geectl".to_string(),
                    options: pr_options(),
                },
                &DryRun::new(false),
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            submitted.reference,
            PullRequestRef::Gitea {
                owner: "openSUSE".to_string(),
                repo: "geectl".to_string(),
                number: 122,
            }
        );
        assert!(submitted.superseded.is_empty());
        assert!(submitted.freshness.is_none());
        assert_eq!(
            submitted.provenance,
            Some(SubmittedProvenance {
                source_repo: "scarabeusiv/geectl".to_string(),
                source_branch: "change-review-state".to_string(),
                base_repo: "openSUSE/geectl".to_string(),
                base_branch: "main".to_string(),
                instance: "https://src.opensuse.org".to_string(),
            })
        );
        assert_eq!(
            http.post_calls()[0].1,
            r#"{"head":"feature","base":"main","title":"Add feature","draft":false}"#
        );
    }

    #[test]
    fn submit_maintenance_gitea_dry_run_files_nothing() {
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/branches/main",
                &branch_json(
                    "main",
                    "e490820bfabf010f5f267335067a52757aca72af2f62b02e38dad0d43a50f7aa",
                ),
            )
            .with_post(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls",
                PR_JSON,
            );
        let gitea = gitea_client(&http);
        let submitted = act_client(None, Some(&gitea))
            .submit_maintenance(
                &MaintenanceTarget::Gitea {
                    owner: "openSUSE".to_string(),
                    repo: "geectl".to_string(),
                    options: pr_options(),
                },
                &DryRun::new(true),
            )
            .unwrap();
        assert!(submitted.is_none());
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn submit_maintenance_gitea_live_refuses_an_unknown_base() {
        // The maintained-branch check: a `--base` the target repo
        // does not carry is refused before anything files.
        let http = FakeHttp::new()
            .with_get_error(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/branches/main",
                ErrorKind::NotFound,
            )
            .with_post(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls",
                PR_JSON,
            );
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .submit_maintenance(
                &MaintenanceTarget::Gitea {
                    owner: "openSUSE".to_string(),
                    repo: "geectl".to_string(),
                    options: pr_options(),
                },
                &DryRun::new(false),
            )
            .expect_err("a maintenance submission to an unknown base must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string()
                .contains("the base branch main does not exist on openSUSE/geectl"),
            "err: {err}"
        );
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn submit_maintenance_gitea_dry_run_refuses_an_unknown_base() {
        // The check runs in dry-run too: a plan naming a base the
        // target does not carry is a plan for a filing that can
        // never land.
        let http = FakeHttp::new().with_get_error(
            "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/branches/main",
            ErrorKind::NotFound,
        );
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .submit_maintenance(
                &MaintenanceTarget::Gitea {
                    owner: "openSUSE".to_string(),
                    repo: "geectl".to_string(),
                    options: pr_options(),
                },
                &DryRun::new(true),
            )
            .expect_err("a dry-run maintenance submission to an unknown base must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string()
                .contains("the base branch main does not exist on openSUSE/geectl"),
            "err: {err}"
        );
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn submit_maintenance_gitea_unknown_base_without_a_token_is_unverifiable() {
        // An anonymous 404 cannot say the base does not exist —
        // only that the check needs a token.
        let http = FakeHttp::new().with_get_error(
            "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/branches/main",
            ErrorKind::NotFound,
        );
        let gitea = GiteaClient::with_base_planning(&http, "https://src.opensuse.org").unwrap();
        let err = act_client(None, Some(&gitea))
            .submit_maintenance(
                &MaintenanceTarget::Gitea {
                    owner: "openSUSE".to_string(),
                    repo: "geectl".to_string(),
                    options: pr_options(),
                },
                &DryRun::new(false),
            )
            .expect_err("an unverifiable maintenance base must fail");
        assert_eq!(err.kind(), ErrorKind::ConfigError);
        assert!(
            err.to_string()
                .contains("cannot verify the maintenance base without a Gitea token"),
            "err: {err}"
        );
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn submit_maintenance_without_its_arm_fails_closed() {
        let http = FakeHttp::new();
        let obs = obs_client(&http);
        let err = act_client(Some(&obs), None)
            .submit_maintenance(
                &MaintenanceTarget::Gitea {
                    owner: "openSUSE".to_string(),
                    repo: "geectl".to_string(),
                    options: pr_options(),
                },
                &DryRun::new(false),
            )
            .expect_err("a Gitea maintenance submission without a Gitea arm must fail");
        assert_eq!(err.kind(), ErrorKind::ConfigError);
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .submit_maintenance(
                &MaintenanceTarget::Obs(incident_payload()),
                &DryRun::new(false),
            )
            .expect_err("an OBS maintenance submission without an OBS arm must fail");
        assert_eq!(err.kind(), ErrorKind::ConfigError);
    }

    #[test]
    fn scmsync_branch_matches_fragment_pin_and_tracking_branch() {
        // A fragment that pins a commit still tracks the branch the
        // `trackingbranch` names; a fragment naming a branch
        // matches it — and only it; no branch at all tracks the
        // default branch only.
        let pinned = parse_scmsync_url(
            "http://127.0.0.1:9/pool/systemd?trackingbranch=factory#deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
        )
        .expect("fixture scmsync parses");
        assert!(scmsync_branch_matches(&pinned, "factory", "factory"));
        assert!(!scmsync_branch_matches(&pinned, "main", "factory"));
        // A pin with no tracking branch — the `_scmsync.obsinfo`
        // shape, which carries no tracking-branch field — tracks
        // the repo's default branch, like a URL with no fragment.
        let pinned_bare = parse_scmsync_url(
            "http://127.0.0.1:9/xmpp/libstrophe#345ba614c05cdf125665cd2733c7ba3873b9a9a9d9f46efdad002e3844e3bbf2",
        )
        .expect("fixture scmsync parses");
        assert!(scmsync_branch_matches(&pinned_bare, "main", "main"));
        assert!(!scmsync_branch_matches(&pinned_bare, "factory", "main"));
        // An abbreviated pin tracks the branch the same way: the
        // fragment is a commit, not a branch name.
        let abbreviated =
            parse_scmsync_url("http://127.0.0.1:9/pool/systemd?trackingbranch=factory#e490820")
                .expect("fixture scmsync parses");
        assert!(scmsync_branch_matches(&abbreviated, "factory", "factory"));
        assert!(!scmsync_branch_matches(&abbreviated, "main", "factory"));
        let fragment_names_a_branch =
            parse_scmsync_url("http://127.0.0.1:9/pool/systemd?trackingbranch=factory#main")
                .expect("fixture scmsync parses");
        assert!(scmsync_branch_matches(
            &fragment_names_a_branch,
            "main",
            "factory"
        ));
        // The fragment wins: the tracking branch does not match
        // when the fragment names another branch.
        assert!(!scmsync_branch_matches(
            &fragment_names_a_branch,
            "factory",
            "factory"
        ));
        let branched = parse_scmsync_url("http://127.0.0.1:9/pool/systemd#factory")
            .expect("fixture scmsync parses");
        assert!(scmsync_branch_matches(&branched, "factory", "factory"));
        assert!(!scmsync_branch_matches(&branched, "main", "factory"));
        let bare =
            parse_scmsync_url("http://127.0.0.1:9/pool/systemd").expect("fixture scmsync parses");
        assert!(scmsync_branch_matches(&bare, "factory", "factory"));
        assert!(!scmsync_branch_matches(&bare, "main", "factory"));
    }

    #[test]
    fn resolve_forward_package_discovers_a_factory_package_by_name() {
        // The live libstrophe shape: `openSUSE:Factory/libstrophe`
        // carries no `<scmsync>` in meta, so the scmsync-prefix
        // search answers empty — the name arm finds it, and the
        // obsinfo fallback verifies repo and branch. The obsinfo
        // revision pins the synced commit, the live shape, so the
        // test covers the pinned forward path. The branch pair is
        // `factory`/`factory`, so only the pin arm matches: a
        // `revision: main` fixture would name the branch `main`
        // and fail to resolve.
        const SHA: &str = "345ba614c05cdf125665cd2733c7ba3873b9a9a9d9f46efdad002e3844e3bbf2";
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/search/package?match=starts-with%28scmsync%2C%27https%3A%2F%2Fsrc.opensuse.org%2Fxmpp%2Flibstrophe%27%29",
                "<collection matches=\"0\"></collection>",
            )
            .with_get(
                "https://api.opensuse.org/search/package?match=%40name%3D%27libstrophe%27",
                "<collection matches=\"1\"><package name=\"libstrophe\" project=\"openSUSE:Factory\"><title>libstrophe</title></package></collection>",
            )
            .with_get(
                "https://api.opensuse.org/source/openSUSE:Factory/libstrophe/_meta",
                "<package name=\"libstrophe\" project=\"openSUSE:Factory\"></package>",
            )
            .with_get(
                "https://api.opensuse.org/source/openSUSE:Factory/libstrophe/_scmsync.obsinfo",
                &format!(
                    "mtime: 1774534342\ncommit: {SHA}\nurl: https://src.opensuse.org/xmpp/libstrophe\nrevision: {SHA}\n"
                ),
            );
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        assert_eq!(
            resolve_forward_package(
                &client,
                "https://src.opensuse.org/xmpp/libstrophe",
                "xmpp",
                "libstrophe",
                "factory",
                "factory",
            )
            .unwrap(),
            Some(("openSUSE:Factory".to_string(), "libstrophe".to_string()))
        );
        // Both searches ran: the prefix search alone would have
        // resolved nothing.
        assert!(
            http.get_calls()
                .iter()
                .any(|(url, _)| url.contains("match=starts-with%28scmsync")),
            "prefix search ran: {:?}",
            http.get_calls()
        );
        assert!(
            http.get_calls()
                .iter()
                .any(|(url, _)| url.contains("match=%40name%3D")),
            "name search ran: {:?}",
            http.get_calls()
        );
    }

    #[test]
    fn resolve_forward_package_refuses_the_same_repo_on_another_host() {
        // The name arm verifies owner/repo only, so a Factory
        // package synced from the same owner/repo on another
        // Gitea host would match it — the host must match the
        // PR's repo host too, or the forward would land against
        // the wrong project's package.
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/search/package?match=starts-with%28scmsync%2C%27https%3A%2F%2Fsrc.opensuse.org%2Fxmpp%2Flibstrophe%27%29",
                "<collection matches=\"0\"></collection>",
            )
            .with_get(
                "https://api.opensuse.org/search/package?match=%40name%3D%27libstrophe%27",
                "<collection matches=\"1\"><package name=\"libstrophe\" project=\"openSUSE:Factory\"><title>libstrophe</title></package></collection>",
            )
            .with_get(
                "https://api.opensuse.org/source/openSUSE:Factory/libstrophe/_meta",
                "<package name=\"libstrophe\" project=\"openSUSE:Factory\"></package>",
            )
            .with_get(
                "https://api.opensuse.org/source/openSUSE:Factory/libstrophe/_scmsync.obsinfo",
                "mtime: 1774534342\ncommit: 345ba614c05cdf125665cd2733c7ba3873b9a9a9d9f46efdad002e3844e3bbf2\nurl: https://code.opensuse.org/xmpp/libstrophe\nrevision: main\n",
            );
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        assert_eq!(
            resolve_forward_package(
                &client,
                "https://src.opensuse.org/xmpp/libstrophe",
                "xmpp",
                "libstrophe",
                "main",
                "main",
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn resolve_forward_package_matches_the_same_repo_host_case_insensitively() {
        // DNS names do not differ by case: an obsinfo URL whose
        // host differs only in case still names the PR's repo.
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/search/package?match=starts-with%28scmsync%2C%27https%3A%2F%2Fsrc.opensuse.org%2Fxmpp%2Flibstrophe%27%29",
                "<collection matches=\"0\"></collection>",
            )
            .with_get(
                "https://api.opensuse.org/search/package?match=%40name%3D%27libstrophe%27",
                "<collection matches=\"1\"><package name=\"libstrophe\" project=\"openSUSE:Factory\"><title>libstrophe</title></package></collection>",
            )
            .with_get(
                "https://api.opensuse.org/source/openSUSE:Factory/libstrophe/_meta",
                "<package name=\"libstrophe\" project=\"openSUSE:Factory\"></package>",
            )
            .with_get(
                "https://api.opensuse.org/source/openSUSE:Factory/libstrophe/_scmsync.obsinfo",
                "mtime: 1774534342\ncommit: 345ba614c05cdf125665cd2733c7ba3873b9a9a9d9f46efdad002e3844e3bbf2\nurl: https://SRC.OPENSUSE.ORG/xmpp/libstrophe\nrevision: main\n",
            );
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        assert_eq!(
            resolve_forward_package(
                &client,
                "https://src.opensuse.org/xmpp/libstrophe",
                "xmpp",
                "libstrophe",
                "main",
                "main",
            )
            .unwrap(),
            Some(("openSUSE:Factory".to_string(), "libstrophe".to_string()))
        );
    }

    #[test]
    fn resolve_forward_package_skips_a_hit_with_an_unusable_obsinfo() {
        // A present-but-unusable obsinfo leaves the hit
        // unverifiable, so the loop skips it and resolves to the
        // healthy hit instead of aborting the forward.
        const SHA: &str = "345ba614c05cdf125665cd2733c7ba3873b9a9a9d9f46efdad002e3844e3bbf2";
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/search/package?match=starts-with%28scmsync%2C%27https%3A%2F%2Fsrc.opensuse.org%2Fxmpp%2Flibstrophe%27%29",
                "<collection matches=\"0\"></collection>",
            )
            .with_get(
                "https://api.opensuse.org/search/package?match=%40name%3D%27libstrophe%27",
                "<collection matches=\"2\"><package name=\"libstrophe\" project=\"home:alice\"><title>libstrophe</title></package><package name=\"libstrophe\" project=\"openSUSE:Factory\"><title>libstrophe</title></package></collection>",
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/libstrophe/_meta",
                "<package name=\"libstrophe\" project=\"home:alice\"></package>",
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/libstrophe/_scmsync.obsinfo",
                "mtime: 1774534342\ncommit: 345ba614c05cdf125665cd2733c7ba3873b9a9a9d9f46efdad002e3844e3bbf2\nurl: https://src.opensuse.org/xmpp/libstrophe\n",
            )
            .with_get(
                "https://api.opensuse.org/source/openSUSE:Factory/libstrophe/_meta",
                "<package name=\"libstrophe\" project=\"openSUSE:Factory\"></package>",
            )
            .with_get(
                "https://api.opensuse.org/source/openSUSE:Factory/libstrophe/_scmsync.obsinfo",
                &format!(
                    "mtime: 1774534342\ncommit: {SHA}\nurl: https://src.opensuse.org/xmpp/libstrophe\nrevision: {SHA}\n"
                ),
            );
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        assert_eq!(
            resolve_forward_package(
                &client,
                "https://src.opensuse.org/xmpp/libstrophe",
                "xmpp",
                "libstrophe",
                "main",
                "main",
            )
            .unwrap(),
            Some(("openSUSE:Factory".to_string(), "libstrophe".to_string()))
        );
    }

    #[test]
    fn resolve_forward_package_skips_the_only_hit_with_an_unusable_obsinfo() {
        // The only hit is unverifiable, so the forward resolves
        // to nothing — it does not abort with a server error.
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/search/package?match=starts-with%28scmsync%2C%27https%3A%2F%2Fsrc.opensuse.org%2Fxmpp%2Flibstrophe%27%29",
                "<collection matches=\"0\"></collection>",
            )
            .with_get(
                "https://api.opensuse.org/search/package?match=%40name%3D%27libstrophe%27",
                "<collection matches=\"1\"><package name=\"libstrophe\" project=\"home:alice\"><title>libstrophe</title></package></collection>",
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/libstrophe/_meta",
                "<package name=\"libstrophe\" project=\"home:alice\"></package>",
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/libstrophe/_scmsync.obsinfo",
                "mtime: 1774534342\ncommit: 345ba614c05cdf125665cd2733c7ba3873b9a9a9d9f46efdad002e3844e3bbf2\nurl: https://src.opensuse.org/xmpp/libstrophe\n",
            );
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        assert_eq!(
            resolve_forward_package(
                &client,
                "https://src.opensuse.org/xmpp/libstrophe",
                "xmpp",
                "libstrophe",
                "main",
                "main",
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn resolve_forward_package_deduplicates_a_hit_found_by_both_searches() {
        // A devel package whose meta carries `<scmsync>` is found
        // by both arms: it is verified once and resolves, not
        // refused as ambiguous with itself.
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/search/package?match=starts-with%28scmsync%2C%27https%3A%2F%2Fsrc.opensuse.org%2Fpool%2Fsystemd%27%29",
                "<collection matches=\"1\"><package name=\"systemd\" project=\"devel:systemd\"><title>systemd</title></package></collection>",
            )
            .with_get(
                "https://api.opensuse.org/search/package?match=%40name%3D%27systemd%27",
                "<collection matches=\"1\"><package name=\"systemd\" project=\"devel:systemd\"><title>systemd</title></package></collection>",
            )
            .with_get(
                "https://api.opensuse.org/source/devel:systemd/systemd/_meta",
                "<package name=\"systemd\" project=\"devel:systemd\"><scmsync>https://src.opensuse.org/pool/systemd#factory</scmsync></package>",
            );
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        assert_eq!(
            resolve_forward_package(
                &client,
                "https://src.opensuse.org/pool/systemd",
                "pool",
                "systemd",
                "factory",
                "factory",
            )
            .unwrap(),
            Some(("devel:systemd".to_string(), "systemd".to_string()))
        );
        // The meta was read once, not once per search arm.
        assert_eq!(
            http.get_calls()
                .iter()
                .filter(|(url, _)| url.ends_with("/_meta"))
                .count(),
            1,
            "meta reads: {:?}",
            http.get_calls()
        );
    }

    #[test]
    fn parse_gitea_full_name_requires_one_non_empty_pair() {
        assert_eq!(
            parse_gitea_full_name("pool/systemd", "gitea:pool/systemd#7").unwrap(),
            ("pool".to_string(), "systemd".to_string())
        );
        for malformed in [
            "pool",
            "pool/systemd/extra",
            "pool/",
            "/systemd",
            "",
            "pool//systemd",
        ] {
            let err = parse_gitea_full_name(malformed, "gitea:pool/systemd#7").unwrap_err();
            assert_eq!(err.kind(), ErrorKind::ServerError, "{malformed}: {err}");
        }
    }

    /// The request XML with the state and the id replaced: the
    /// re-read after a level act answers the state the act moved
    /// the request to, and the id matches the handle.
    fn request_xml_accepted() -> String {
        REQUEST_XML
            .replace("name=\"review\"", "name=\"accepted\"")
            .replace("id=\"123\"", "id=\"1398977\"")
    }

    /// A project meta with no branch marker: the cleanup skips the
    /// source, planning nothing.
    const PROJECT_META_XML: &str =
        r#"<project name="xyz"><title>t</title><description>plain</description></project>"#;

    /// A repo JSON, shaped like Gitea 1.24.7 answers.
    const REPO_JSON: &str = r#"{"owner": {"login": "openSUSE"}, "name": "geectl", "full_name": "openSUSE/geectl", "parent": null, "default_branch": "main", "private": false, "clone_url": "https://src.opensuse.org/openSUSE/geectl.git", "ssh_url": "gitea@src.opensuse.org:openSUSE/geectl.git", "permissions": {"admin": true, "push": true, "pull": true}}"#;

    fn merge_options() -> MergeOptions<'static> {
        MergeOptions {
            comment: Some("Merging."),
            method: None,
            force: false,
            forward: true,
            forward_message: None,
            allow_missing_factory_deps: &[],
        }
    }

    #[test]
    fn merge_with_forward_obs_dry_run_plans_forward_and_cleanup() {
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/request/1398977?withhistory=1",
                REQUEST_XML,
            )
            .with_get(
                "https://api.opensuse.org/source/xyz/_meta",
                PROJECT_META_XML,
            );
        let obs = obs_client(&http);
        let dry = DryRun::new(true);
        let outcome = act_client(Some(&obs), None)
            .merge_with_forward(&obs_ref(), &merge_options(), &dry)
            .unwrap();
        assert!(outcome.status.is_none());
        assert_eq!(
            outcome.forward,
            MergeForwardOutcome::Planned {
                preflight_skipped: false
            }
        );
        assert!(outcome.cleanup_plan.is_empty());
        match &outcome.cleanup {
            MergeCleanupOutcome::Obs(cleanup) => {
                assert_eq!(cleanup.id, 123);
                assert_eq!(cleanup.outcomes.len(), 1);
                assert_eq!(cleanup.outcomes[0].source_project, "xyz");
                assert_eq!(cleanup.outcomes[0].source_package, "abc");
                assert!(matches!(
                    &cleanup.outcomes[0].package,
                    CleanupStep::Skipped { reason }
                        if reason == crate::obs::request::NO_BRANCH_MARKER_REASON
                ));
            }
            other => panic!("expected the OBS cleanup, got {other:?}"),
        }
        assert!(http.post_calls().is_empty());
        assert_eq!(dry.plan().len(), 1);
        assert!(dry.plan()[0].contains("to accepted"));
    }

    #[test]
    fn merge_with_forward_obs_live_forwards_nothing_and_cleans_up() {
        let http = FakeHttp::new()
            .with_post(
                "https://api.opensuse.org/request/1398977?cmd=changestate&newstate=accepted",
                "<status code=\"ok\" />",
            )
            .with_get(
                "https://api.opensuse.org/request/1398977?withhistory=1",
                &request_xml_accepted(),
            )
            .with_get(
                "https://api.opensuse.org/source/xyz/_meta",
                PROJECT_META_XML,
            );
        let obs = obs_client(&http);
        let outcome = act_client(Some(&obs), None)
            .merge_with_forward(&obs_ref(), &merge_options(), &DryRun::new(false))
            .unwrap();
        assert_eq!(outcome.status, Some(PullRequestStatus::Merged));
        assert!(outcome.cleanup_plan.is_empty());
        match &outcome.forward {
            MergeForwardOutcome::Obs(forward) => {
                assert_eq!(forward.id, 1398977);
                assert_eq!(forward.actions.len(), 1);
                assert!(matches!(
                    &forward.actions[0],
                    ForwardActionResult::Skipped {
                        source,
                        reason,
                        no_recorded_devel: None,
                    } if source == "xyz/abc" && reason == "the action names no target project"
                ));
            }
            other => panic!("expected the OBS forward, got {other:?}"),
        }
        match &outcome.cleanup {
            MergeCleanupOutcome::Obs(cleanup) => {
                assert_eq!(cleanup.id, 1398977);
                assert_eq!(cleanup.outcomes.len(), 1);
                assert!(matches!(
                    &cleanup.outcomes[0].package,
                    CleanupStep::Skipped { reason }
                        if reason == crate::obs::request::NO_BRANCH_MARKER_REASON
                ));
            }
            other => panic!("expected the OBS cleanup, got {other:?}"),
        }
        assert_eq!(http.post_calls().len(), 1);
    }

    #[test]
    fn merge_with_forward_obs_reread_failure_still_forwards_and_cleans_up() {
        // The accept landed, but the status re-read fails: the
        // first GET of the request errors, and the cleanup's later
        // GET answers the canned accepted body. The merge still
        // succeeds — the re-read failure is folded into the
        // outcome, never the merge failing — and the forward and
        // the cleanup still run after it.
        let http = FakeHttp::new()
            .with_post(
                "https://api.opensuse.org/request/1398977?cmd=changestate&newstate=accepted",
                "<status code=\"ok\" />",
            )
            .with_get(
                "https://api.opensuse.org/request/1398977?withhistory=1",
                &request_xml_accepted(),
            )
            .with_get_error_sequence(
                "https://api.opensuse.org/request/1398977?withhistory=1",
                &[ErrorKind::NetworkError],
            )
            .with_get(
                "https://api.opensuse.org/source/xyz/_meta",
                PROJECT_META_XML,
            );
        let obs = obs_client(&http);
        let outcome = act_client(Some(&obs), None)
            .merge_with_forward(&obs_ref(), &merge_options(), &DryRun::new(false))
            .unwrap();
        assert!(outcome.status.is_none());
        assert!(outcome.reread_error.is_some());
        assert!(outcome.cleanup_plan.is_empty());
        match &outcome.forward {
            MergeForwardOutcome::Obs(forward) => {
                assert_eq!(forward.id, 1398977);
                assert_eq!(forward.actions.len(), 1);
            }
            other => panic!("expected the OBS forward, got {other:?}"),
        }
        match &outcome.cleanup {
            MergeCleanupOutcome::Obs(cleanup) => {
                assert_eq!(cleanup.id, 1398977);
                assert_eq!(cleanup.outcomes.len(), 1);
            }
            other => panic!("expected the OBS cleanup, got {other:?}"),
        }
        assert_eq!(http.post_calls().len(), 1);
    }

    #[test]
    fn merge_with_forward_obs_method_is_refused_before_any_call() {
        let http = FakeHttp::new();
        let obs = obs_client(&http);
        let options = MergeOptions {
            method: Some(GiteaMergeMethod::Squash),
            ..merge_options()
        };
        let err = act_client(Some(&obs), None)
            .merge_with_forward(&obs_ref(), &options, &DryRun::new(false))
            .expect_err("a merge method on an OBS ref must fail");
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(err.to_string().contains("--method squash"));
        assert!(http.post_calls().is_empty());
        assert!(http.get_calls().is_empty());
    }

    #[test]
    fn merge_with_forward_obs_no_forward_is_refused_before_any_call() {
        let http = FakeHttp::new();
        let obs = obs_client(&http);
        let options = MergeOptions {
            forward: false,
            ..merge_options()
        };
        let err = act_client(Some(&obs), None)
            .merge_with_forward(&obs_ref(), &options, &DryRun::new(false))
            .expect_err("a --no-forward on an OBS ref must fail");
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(err.to_string().contains("--no-forward"));
        assert!(http.post_calls().is_empty());
        assert!(http.get_calls().is_empty());
    }

    #[test]
    fn merge_with_forward_gitea_no_forward_skips_obs() {
        let http = FakeHttp::new()
            .with_post(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/merge",
                "",
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                &pr_json_with_state("closed", true),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                REVIEWS_JSON,
            );
        let gitea = gitea_client(&http);
        let options = MergeOptions {
            comment: None,
            forward: false,
            ..merge_options()
        };
        let outcome = act_client(None, Some(&gitea))
            .merge_with_forward(&gitea_ref(), &options, &DryRun::new(false))
            .unwrap();
        assert_eq!(outcome.status, Some(PullRequestStatus::Merged));
        assert_eq!(outcome.forward, MergeForwardOutcome::NotRequested);
        assert!(matches!(
            &outcome.cleanup,
            MergeCleanupOutcome::NotRun { error } if error.contains("OBS credentials")
        ));
        assert_eq!(http.post_calls().len(), 1);
    }

    #[test]
    fn merge_with_forward_gitea_forward_without_obs_fails_before_merge() {
        let http = FakeHttp::new();
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .merge_with_forward(&gitea_ref(), &merge_options(), &DryRun::new(false))
            .expect_err("a Gitea merge with a forward and no OBS arm must fail");
        assert_eq!(err.kind(), ErrorKind::ConfigError);
        assert!(err
            .to_string()
            .contains("cannot merge a Gitea pull request without OBS credentials"));
        assert!(http.post_calls().is_empty());
        assert!(http.get_calls().is_empty());
    }

    #[test]
    fn merge_with_forward_gitea_dry_run_without_obs_credentials_plans_unverified() {
        let http = FakeHttp::new();
        let obs = ObsClient::with_credentials(&http, Credentials::None).unwrap();
        let gitea = gitea_client(&http);
        let dry = DryRun::new(true);
        let outcome = act_client(Some(&obs), Some(&gitea))
            .merge_with_forward(&gitea_ref(), &merge_options(), &dry)
            .unwrap();
        assert!(outcome.status.is_none());
        assert_eq!(
            outcome.forward,
            MergeForwardOutcome::Planned {
                preflight_skipped: true
            }
        );
        assert!(matches!(
            &outcome.cleanup,
            MergeCleanupOutcome::NotRun { error } if error.contains("without OBS credentials")
        ));
        assert!(http.post_calls().is_empty());
        assert!(http.get_calls().is_empty());
        assert_eq!(dry.plan().len(), 1);
        assert!(dry.plan()[0].contains("merge pull request openSUSE/geectl#122"));
    }

    #[test]
    fn merge_with_forward_gitea_preflight_refuses_ambiguous_package() {
        // Two OBS packages sync the base repo and branch: the
        // preflight refuses before the merge lands, so the pull
        // request stays open and nothing is posted.
        use crate::url::build_url;
        let match_expr = "starts-with(scmsync,'https://src.opensuse.org/openSUSE/geectl')";
        let search_url = build_url(
            "https://api.opensuse.org",
            &["search", "package"],
            &[("match", match_expr)],
        );
        let search_xml = "<collection matches=\"2\"><package name=\"geectl\" project=\"home:foo\"><title>t</title><description>d</description></package><package name=\"geectl\" project=\"home:bar\"><title>t</title><description>d</description></package></collection>";
        let meta_xml = "<package name=\"geectl\" project=\"home:foo\"><title>t</title><description>d</description><scmsync>https://src.opensuse.org/openSUSE/geectl#main</scmsync></package>";
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                PR_JSON,
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl",
                REPO_JSON,
            )
            .with_get(&search_url, search_xml)
            .with_get(
                "https://api.opensuse.org/search/package?match=%40name%3D%27geectl%27",
                search_xml,
            )
            .with_get(
                "https://api.opensuse.org/source/home:foo/geectl/_meta",
                meta_xml,
            )
            .with_get(
                "https://api.opensuse.org/source/home:bar/geectl/_meta",
                meta_xml,
            );
        let obs = obs_client(&http);
        let gitea = gitea_client(&http);
        let err = act_client(Some(&obs), Some(&gitea))
            .merge_with_forward(&gitea_ref(), &merge_options(), &DryRun::new(false))
            .expect_err("an ambiguous forward package must fail the preflight");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains(
            "more than one OBS package is synced from https://src.opensuse.org/openSUSE/geectl#main"
        ));
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn commit_pin_supported_is_gitea_only() {
        assert!(!PullRequestClient::commit_pin_supported(&obs_ref()));
        assert!(PullRequestClient::commit_pin_supported(&gitea_ref()));
    }

    #[test]
    fn search_states_a_gitea_arm_cannot_produce_are_refused() {
        // No Gitea pull request can ever be declined, withdrawn,
        // superseded, or deleted: a filter naming one with the
        // Gitea arm in scope fails as invalid input instead of
        // silently returning nothing from that arm.
        let http = FakeHttp::new();
        let obs = obs_client(&http);
        let gitea = gitea_client(&http);
        let client = PullRequestClient::new(Some(&obs), Some(&gitea));
        for state in [
            PullRequestStatus::Declined,
            PullRequestStatus::Withdrawn,
            PullRequestStatus::Superseded,
            PullRequestStatus::Deleted,
        ] {
            for backend in [None, Some(PullRequestBackend::Gitea)] {
                let query = PullRequestSearch {
                    backend,
                    states: vec![state],
                    ..Default::default()
                };
                let err = client
                    .search(&query)
                    .expect_err("a state the Gitea arm cannot produce must fail with it in scope");
                assert_eq!(err.kind(), ErrorKind::InvalidInput);
                assert!(err.to_string().contains(state.as_str()));
            }
            // Scoped to OBS, the same state is fine: the OBS arm
            // can produce it, so the state check passes against
            // the runnable arm.
            let query = PullRequestSearch {
                backend: Some(PullRequestBackend::Obs),
                states: vec![state],
                ..Default::default()
            };
            assert!(query.validate_states(&[PullRequestBackend::Obs]).is_ok());
        }
    }

    #[test]
    fn search_states_both_arms_can_produce_are_accepted() {
        for states in [
            vec![],
            vec![PullRequestStatus::Open],
            vec![PullRequestStatus::Merged],
            vec![PullRequestStatus::Open, PullRequestStatus::Merged],
        ] {
            for backend in [
                None,
                Some(PullRequestBackend::Obs),
                Some(PullRequestBackend::Gitea),
            ] {
                let query = PullRequestSearch {
                    backend,
                    states: states.clone(),
                    ..Default::default()
                };
                assert!(query.validate().is_ok());
                assert!(query
                    .validate_states(&[PullRequestBackend::Obs, PullRequestBackend::Gitea])
                    .is_ok());
            }
        }
    }

    #[test]
    fn search_unscoped_state_runs_the_arm_that_can_produce_it() {
        // The state filter is validated against the arms that
        // run, not the arms in scope: an unscoped `--state
        // closed` with only the Gitea arm configured runs the
        // Gitea arm and names OBS as skipped, instead of failing
        // before arm selection — and the mirror case runs OBS
        // alone for a state Gitea cannot produce.
        let closed_122 = PR_JSON.replace("\"state\": \"open\"", "\"state\": \"closed\"");
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/issues/search?type=pulls&state=closed&page=1&limit=50",
                &format!("[{}]", issue_json(122, "closed", false, "scarabeusiv")),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                &closed_122,
            );
        let gitea = gitea_client(&http);
        let query = PullRequestSearch {
            states: vec![PullRequestStatus::Closed],
            ..Default::default()
        };
        let result = PullRequestClient::new(None, Some(&gitea))
            .search(&query)
            .unwrap();
        assert_eq!(result.summaries.len(), 1);
        assert_eq!(result.summaries[0].status, PullRequestStatus::Closed);
        assert_eq!(result.searched, vec![PullRequestBackend::Gitea]);
        assert_eq!(result.skipped, vec![PullRequestBackend::Obs]);

        let collection = format!("<collection matches=\"1\">\n{REQUEST_XML}\n</collection>");
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/search/request?match=state%5B%40name%3D%27declined%27%5D",
            &collection,
        );
        let obs = obs_client(&http);
        let query = PullRequestSearch {
            states: vec![PullRequestStatus::Declined],
            ..Default::default()
        };
        let result = PullRequestClient::new(Some(&obs), None)
            .search(&query)
            .unwrap();
        assert_eq!(result.summaries.len(), 1);
        assert_eq!(result.searched, vec![PullRequestBackend::Obs]);
        assert_eq!(result.skipped, vec![PullRequestBackend::Gitea]);
    }

    #[test]
    fn search_obs_scopes_reviewer_server_side() {
        // The reviewer reaches the OBS search as an open review
        // addressed to the login; with no explicit states the
        // default narrows to the states a request can still be
        // reviewed in.
        let collection = format!("<collection matches=\"1\">\n{REQUEST_XML}\n</collection>");
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/search/request?match=review%5B%40by_user%3D%27plusky%27%20and%20%40state%3D%27new%27%5D%20and%20state%5B%40name%3D%27new%27%20or%20%40name%3D%27review%27%5D",
            &collection,
        );
        let obs = obs_client(&http);
        let client = PullRequestClient::new(Some(&obs), None);
        let query = PullRequestSearch {
            backend: Some(PullRequestBackend::Obs),
            reviewer: Some("plusky".to_string()),
            ..Default::default()
        };
        let summaries = client.search(&query).unwrap().summaries;
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].reference, PullRequestRef::Obs(123));
    }

    #[test]
    fn search_reviewer_is_accepted_on_both_arms() {
        // The reviewer filter is no longer Gitea-only: OBS
        // supports it server-side (an open review addressed to the
        // login), so it validates unscoped and on either arm.
        for backend in [
            None,
            Some(PullRequestBackend::Obs),
            Some(PullRequestBackend::Gitea),
        ] {
            let query = PullRequestSearch {
                backend,
                reviewer: Some("plusky".to_string()),
                ..Default::default()
            };
            assert!(query.validate().is_ok());
        }
    }

    #[test]
    fn multi_action_obs_request_carries_its_action_count() {
        // The unified endpoints are the first action's only: the
        // count says how many actions the request carries, so a
        // multi-action request no longer reads as a single-action
        // one. REQUEST_XML carries a submit and an add_role.
        let collection = format!("<collection matches=\"1\">\n{REQUEST_XML}\n</collection>");
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/request/123?withhistory=1",
                REQUEST_XML,
            )
            .with_get(
                "https://api.opensuse.org/search/request?match=state%5B%40name%3D%27new%27%20or%20%40name%3D%27review%27%20or%20%40name%3D%27declined%27%5D",
                &collection,
            );
        let obs = obs_client(&http);
        let client = PullRequestClient::new(Some(&obs), None);
        let pr = client.show(&PullRequestRef::Obs(123)).unwrap();
        assert_eq!(pr.action_count, 2);
        assert_eq!(pr.source.repository, "xyz/abc");
        let query = PullRequestSearch {
            backend: Some(PullRequestBackend::Obs),
            ..Default::default()
        };
        let summaries = client.search(&query).unwrap().summaries;
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].action_count, 2);
    }

    #[test]
    fn gitea_pull_request_carries_one_action() {
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                PR_JSON,
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                REVIEWS_JSON,
            );
        let gitea = gitea_client(&http);
        let client = PullRequestClient::new(None, Some(&gitea));
        let pr = client.show(&gitea_ref()).unwrap();
        assert_eq!(pr.action_count, 1);
    }

    #[test]
    fn withdraw_gitea_with_a_comment_posts_the_outcome() {
        // The outcome is recorded in the posted comment in
        // parseable form, so a closed pull request still says
        // whether it was withdrawn.
        let http = FakeHttp::new()
            .with_post(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/issues/122/comments",
                r#"{"id": 7, "user": {"login": "plusky"}, "body": "Withdrawn: Going another way.", "created_at": "2026-11-22T19:52:58Z"}"#,
            )
            .with_patch(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/issues/122",
                &issue_json(122, "closed", false, "scarabeusiv"),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122",
                &pr_json_with_state("closed", false),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls/122/reviews?page=1&limit=50",
                REVIEWS_JSON,
            );
        let gitea = gitea_client(&http);
        let outcome = act_client(None, Some(&gitea))
            .withdraw(
                &gitea_ref(),
                Some("Going another way."),
                &DryRun::new(false),
            )
            .unwrap();
        assert_eq!(outcome.status, Some(PullRequestStatus::Closed));
        assert_eq!(outcome.reread_error, None);
        let posts = http.post_calls();
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0].1, r#"{"body":"Withdrawn: Going another way."}"#);
        assert_eq!(http.patch_calls().len(), 1);
    }

    /// An OBS-native checkout for the `submit_from_checkout`
    /// tests: `home:alice/foo` at rev 1, mirroring the CLI
    /// submit fixture. `git` shells out to the `git` binary.
    fn obs_submit_checkout() -> (tempfile::TempDir, WorkingCopy) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .current_dir(root)
                .args(args)
                .output()
                .unwrap()
        };
        assert!(git(&["init", "--quiet"]).status.success());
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
        assert!(git(&[
            "commit",
            "--quiet",
            "--no-verify",
            "-m",
            "geectl base 1 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ])
        .status
        .success());
        for (key, value) in [
            ("geectl.apiurl", "https://api.opensuse.org"),
            ("geectl.project", "home:alice"),
            ("geectl.package", "foo"),
            ("geectl.backend", "obs"),
            ("geectl.base-rev", "1"),
            ("geectl.base-srcmd5", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        ] {
            assert!(git(&["config", "--local", key, value]).status.success());
        }
        let wc = crate::working_copy::open(root).unwrap();
        (dir, wc)
    }

    fn obs_submit_filing_without_description() -> SubmitFiling {
        SubmitFiling {
            target_project: Some("home:devel".to_string()),
            changes_entry: Some("- Update to 1.1.".to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn obs_submit_target_derives_the_description_from_title_and_body() {
        let (_dir, wc) = obs_submit_checkout();
        let mut filing = obs_submit_filing_without_description();
        filing.title = Some("Update foo".to_string());
        filing.body = Some("The body.".to_string());
        let SubmitTarget::Obs(payload) = obs_submit_target(&wc, &filing).unwrap() else {
            panic!("an OBS checkout files an OBS target");
        };
        assert_eq!(payload.description(), "Update foo\n\nThe body.");
        // A title alone is the whole description.
        let mut filing = obs_submit_filing_without_description();
        filing.title = Some("Update foo".to_string());
        let SubmitTarget::Obs(payload) = obs_submit_target(&wc, &filing).unwrap() else {
            panic!("an OBS checkout files an OBS target");
        };
        assert_eq!(payload.description(), "Update foo");
        // Two spellings at once are refused; a body without a
        // title is not a spelling at all.
        let mut filing = obs_submit_filing_without_description();
        filing.description = Some("Update foo".to_string());
        filing.title = Some("Update foo".to_string());
        let err = obs_submit_target(&wc, &filing).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("not both"));
        let mut filing = obs_submit_filing_without_description();
        filing.body = Some("The body.".to_string());
        let err = obs_submit_target(&wc, &filing).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("--description or --title"));
        // A whitespace-only title with a body is refused: it would
        // file a blank headline, which the description check alone
        // cannot catch (the body makes the description non-blank).
        let mut filing = obs_submit_filing_without_description();
        filing.title = Some("   ".to_string());
        filing.body = Some("The body.".to_string());
        let err = obs_submit_target(&wc, &filing).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("--title must not be blank"));
        // The same refusal fires with no body: the check sits
        // before composition, so a title-only whitespace title
        // is refused too, not passed to the payload.
        let mut filing = obs_submit_filing_without_description();
        filing.title = Some("   ".to_string());
        let err = obs_submit_target(&wc, &filing).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("--title must not be blank"));
    }

    /// A git-backed checkout for the `submit_from_checkout`
    /// tests: `home:alice/foo` tracking the fork
    /// `scarabeus_iv/foo`, on `main`, mirroring the CLI submit
    /// fixture.
    fn git_submit_checkout() -> (tempfile::TempDir, WorkingCopy) {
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
        assert!(git(&[
            "config",
            "--local",
            "remote.origin.url",
            "https://src.opensuse.org/scarabeus_iv/foo",
        ])
        .status
        .success());
        for (key, value) in [
            ("geectl.apiurl", "https://api.opensuse.org"),
            ("geectl.project", "home:alice"),
            ("geectl.package", "foo"),
            ("geectl.backend", "git"),
            ("geectl.base-rev", head.as_str()),
            ("geectl.base-srcmd5", ""),
        ] {
            assert!(git(&["config", "--local", key, value]).status.success());
        }
        let wc = crate::working_copy::open(root).unwrap();
        (dir, wc)
    }

    fn obs_submit_filing() -> SubmitFiling {
        SubmitFiling {
            target_project: Some("home:devel".to_string()),
            description: Some("Update foo".to_string()),
            changes_entry: Some("- Update to 1.1.".to_string()),
            ..Default::default()
        }
    }

    fn gitea_submit_filing() -> SubmitFiling {
        SubmitFiling {
            repo: Some("openSUSE/geectl".to_string()),
            base: Some("main".to_string()),
            title: Some("Update foo".to_string()),
            ..Default::default()
        }
    }

    /// The OBS directory listing at the checkout's base: rev 1,
    /// the base srcmd5.
    const OBS_LISTING_REV1: &str = "<directory name=\"foo\" rev=\"1\" srcmd5=\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\" vrev=\"1\"><entry md5=\"9444ad22a238286bca9bf649b2aef01d\" mtime=\"1282047302\" name=\"foo.spec\" size=\"10\" /></directory>";

    /// The fork the git checkout syncs from, with its parent: the
    /// target the filing resolves and verifies against.
    fn fork_repo_json() -> String {
        r#"{"id": 7, "owner": {"login": "scarabeus_iv"}, "name": "foo", "full_name": "scarabeus_iv/foo", "description": "", "empty": true, "private": false, "fork": true, "parent": {"owner": {"login": "openSUSE"}, "name": "geectl", "full_name": "openSUSE/geectl"}, "html_url": "https://src.opensuse.org/scarabeus_iv/foo", "ssh_url": "gitea@src.opensuse.org:scarabeus_iv/foo.git", "clone_url": "https://src.opensuse.org/scarabeus_iv/foo.git", "default_branch": "main", "created_at": "2026-11-21T00:00:00Z"}"#.to_string()
    }

    /// A branch JSON body, shaped like Gitea 1.24.7 answers.
    fn branch_json(name: &str, sha: &str) -> String {
        format!(
            r#"{{"name": "{name}", "commit": {{"id": "{sha}", "message": "OBS bridge sync"}}, "protected": false}}"#
        )
    }

    #[test]
    fn submit_from_checkout_obs_dry_run_plans_without_filing() {
        let (_dir, wc) = obs_submit_checkout();
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/public/source/home:alice/foo",
            OBS_LISTING_REV1,
        );
        let obs = obs_client(&http);
        let outcome = act_client(Some(&obs), None)
            .submit_from_checkout(&wc, &obs_submit_filing(), None, None, &DryRun::new(true))
            .unwrap();
        assert_eq!(outcome.submitted, None);
        let SubmitTarget::Obs(payload) = &outcome.target else {
            panic!("an OBS checkout must resolve an OBS target");
        };
        assert_eq!(payload.source_project(), "home:alice");
        assert_eq!(payload.source_package(), "foo");
        assert_eq!(payload.target_project(), "home:devel");
        assert_eq!(payload.target_package(), "foo");
        assert!(http.post_calls().is_empty());
        // Only the checkout listing read ran: the Factory-record
        // arm is skipped for a home target, which can never be a
        // devel project — no Factory meta stub is registered, so
        // a read would fail the test.
        assert_eq!(http.get_calls().len(), 1);
    }

    #[test]
    fn submit_from_checkout_obs_live_files() {
        let (_dir, wc) = obs_submit_checkout();
        // The open-request search URL comes from the client, like
        // the payload filing tests compute it — never hardcoded —
        // and is scoped to the filing's hop.
        let search_url = {
            let probe = FakeHttp::new();
            obs_client(&probe)
                .search_url_for_target("home:alice", "foo", "home:devel", "foo")
                .unwrap()
        };
        let http = with_filing_spec_versions(
            FakeHttp::new(),
            "home:alice",
            "foo",
            "2.0",
            "home:devel",
            "foo",
            "1.0",
        )
        .with_get(
            "https://api.opensuse.org/source/home:devel/_meta",
            "<project name=\"home:devel\"><title>Home devel</title></project>",
        )
        .with_get(
            "https://api.opensuse.org/public/source/home:alice/foo",
            OBS_LISTING_REV1,
        )
        .with_get(&search_url, "<collection matches=\"0\"></collection>")
        .with_post(
            "https://api.opensuse.org/request?cmd=create",
            "<request id=\"1400001\" creator=\"scarabeus_iv\"></request>",
        );
        let obs = obs_client(&http);
        let outcome = act_client(Some(&obs), None)
            .submit_from_checkout(&wc, &obs_submit_filing(), None, None, &DryRun::new(false))
            .unwrap();
        assert_eq!(
            outcome.submitted,
            Some(Submitted {
                reference: PullRequestRef::Obs(1400001),
                superseded: vec![],
                provenance: None,
                freshness: Some(FreshnessOutcome::SkippedNoClient),
            })
        );
        let SubmitTarget::Obs(payload) = &outcome.target else {
            panic!("an OBS checkout must resolve an OBS target");
        };
        assert_eq!(payload.target_project(), "home:devel");
        assert_eq!(http.get_calls().len(), 5);
        assert_eq!(http.post_calls().len(), 1);
    }

    #[test]
    fn refuse_obs_flags_rejects_allow_missing_factory_dep() {
        let mut filing = gitea_submit_filing();
        filing.allow_missing_factory_deps = vec!["baz".to_string()];
        let err = refuse_obs_flags(&filing).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(
            err.to_string().contains("--allow-missing-factory-dep"),
            "{err}"
        );
    }

    #[test]
    fn submit_from_checkout_obs_missing_dep_allowed_by_flag_files() {
        // The checkout's spec adds a hard dep Factory does not
        // hold; named with the allow flag on the filing, the
        // unified submit files instead of refusing — the flag
        // reaches `SrFiling` on this path too.
        let (_dir, wc) = obs_submit_checkout();
        let search_url = {
            let probe = FakeHttp::new();
            obs_client(&probe)
                .search_url_for_target("home:alice", "foo", "home:devel", "foo")
                .unwrap()
        };
        let http = with_filing_spec_versions(
            FakeHttp::new(),
            "home:alice",
            "foo",
            "2.0",
            "home:devel",
            "foo",
            "1.0",
        )
        .with_get(
            "https://api.opensuse.org/source/home:alice/foo/foo.spec",
            "Name: foo\nVersion: 2.0\nRequires: shared-dep\nRequires: baz\n",
        )
        .with_get_error(
            "https://api.opensuse.org/source/openSUSE:Factory/baz/_meta",
            ErrorKind::NotFound,
        )
        .with_get(
            "https://api.opensuse.org/public/source/home:alice/foo",
            OBS_LISTING_REV1,
        )
        .with_get(&search_url, "<collection matches=\"0\"></collection>")
        .with_post(
            "https://api.opensuse.org/request?cmd=create",
            "<request id=\"1400001\" creator=\"scarabeus_iv\"></request>",
        );
        let obs = obs_client(&http);
        let mut filing = obs_submit_filing();
        filing.allow_missing_factory_deps = vec!["baz".to_string()];
        let outcome = act_client(Some(&obs), None)
            .submit_from_checkout(&wc, &filing, None, None, &DryRun::new(false))
            .unwrap();
        assert_eq!(
            outcome.submitted,
            Some(Submitted {
                reference: PullRequestRef::Obs(1400001),
                superseded: vec![],
                provenance: None,
                freshness: Some(FreshnessOutcome::SkippedNoClient),
            })
        );
        assert_eq!(http.post_calls().len(), 1);
    }

    #[test]
    fn submit_from_checkout_gitea_dry_run_plans_without_filing() {
        let (_dir, wc) = git_submit_checkout();
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/scarabeus_iv/foo",
                &fork_repo_json(),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/branches/main",
                &branch_json(
                    "main",
                    "e490820bfabf010f5f267335067a52757aca72af2f62b02e38dad0d43a50f7aa",
                ),
            );
        let gitea = gitea_client(&http);
        let outcome = act_client(None, Some(&gitea))
            .submit_from_checkout(
                &wc,
                &gitea_submit_filing(),
                Some("test-token"),
                None,
                &DryRun::new(true),
            )
            .unwrap();
        assert_eq!(outcome.submitted, None);
        let SubmitTarget::Gitea {
            owner,
            repo,
            options,
        } = &outcome.target
        else {
            panic!("a git checkout must resolve a Gitea target");
        };
        assert_eq!(owner, "openSUSE");
        assert_eq!(repo, "geectl");
        assert_eq!(options.head, "scarabeus_iv:main");
        assert_eq!(options.base, "main");
        assert_eq!(options.title, "Update foo");
        assert!(http.post_calls().is_empty());
        assert_eq!(http.get_calls().len(), 2);
    }

    #[test]
    fn submit_from_checkout_gitea_live_without_a_token_fails_closed() {
        let (_dir, wc) = git_submit_checkout();
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/scarabeus_iv/foo",
                &fork_repo_json(),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/branches/main",
                &branch_json(
                    "main",
                    "e490820bfabf010f5f267335067a52757aca72af2f62b02e38dad0d43a50f7aa",
                ),
            );
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .submit_from_checkout(&wc, &gitea_submit_filing(), None, None, &DryRun::new(false))
            .expect_err("a live git-backed filing without a token must fail closed");
        assert_eq!(err.kind(), ErrorKind::ConfigError);
        assert!(err
            .to_string()
            .contains("a git-backed submit needs a Gitea token"));
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn submit_from_checkout_gitea_live_files() {
        // A live git-backed filing, end to end: the pre-filing
        // fetch goes to a local bare repo through an `insteadOf`
        // rewrite of the fork URL, so no network runs; the create
        // POST is the only mutation, and the filed submission
        // carries the create answer's provenance. The bare repo
        // lives in its own tempdir, outside the checkout, so the
        // checkout stays clean.
        let (_dir, wc) = git_submit_checkout();
        let bare_dir = tempfile::tempdir().unwrap();
        let bare = bare_dir.path().join("bare");
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .current_dir(&wc.root)
                .args(args)
                .output()
                .unwrap()
        };
        assert!(
            git(&["init", "--bare", "-b", "main", bare.to_str().unwrap()])
                .status
                .success()
        );
        assert!(git(&["push", "--quiet", bare.to_str().unwrap(), "main"])
            .status
            .success());
        assert!(git(&[
            "config",
            "--local",
            &format!("url.{}.insteadOf", bare.to_str().unwrap()),
            "https://src.opensuse.org/scarabeus_iv/foo",
        ])
        .status
        .success());
        let created = PR_JSON
            .replace("\"number\": 122", "\"number\": 123")
            .replace("\"ref\": \"change-review-state\"", "\"ref\": \"main\"")
            .replace(
                "\"label\": \"scarabeusiv:change-review-state\"",
                "\"label\": \"scarabeus_iv:main\"",
            )
            .replace(
                "\"full_name\": \"scarabeusiv/geectl\"",
                "\"full_name\": \"scarabeus_iv/foo\"",
            );
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/scarabeus_iv/foo",
                &fork_repo_json(),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/branches/main",
                &branch_json(
                    "main",
                    "e490820bfabf010f5f267335067a52757aca72af2f62b02e38dad0d43a50f7aa",
                ),
            )
            .with_post(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls",
                &created,
            );
        let gitea = gitea_client(&http);
        let outcome = act_client(None, Some(&gitea))
            .submit_from_checkout(
                &wc,
                &gitea_submit_filing(),
                Some("test-token"),
                None,
                &DryRun::new(false),
            )
            .unwrap();
        assert_eq!(
            outcome.submitted,
            Some(Submitted {
                reference: PullRequestRef::Gitea {
                    owner: "openSUSE".to_string(),
                    repo: "geectl".to_string(),
                    number: 123,
                },
                superseded: vec![],
                provenance: Some(SubmittedProvenance {
                    source_repo: "scarabeus_iv/foo".to_string(),
                    source_branch: "main".to_string(),
                    base_repo: "openSUSE/geectl".to_string(),
                    base_branch: "main".to_string(),
                    instance: "https://src.opensuse.org".to_string(),
                }),
                freshness: None,
            })
        );
        let SubmitTarget::Gitea {
            owner,
            repo,
            options,
        } = &outcome.target
        else {
            panic!("a git checkout must resolve a Gitea target");
        };
        assert_eq!(owner, "openSUSE");
        assert_eq!(repo, "geectl");
        assert_eq!(options.head, "scarabeus_iv:main");
        assert_eq!(options.base, "main");
        assert_eq!(options.title, "Update foo");
        assert_eq!(http.get_calls().len(), 2);
        let posts = http.post_calls();
        assert_eq!(posts.len(), 1);
        assert_eq!(
            posts[0].0,
            "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls"
        );
        assert!(posts[0].1.contains("\"head\":\"scarabeus_iv:main\""));
        assert!(posts[0].1.contains("\"title\":\"Update foo\""));
    }

    /// A flags-only filing: `--repo`, `--head` and `--base` all
    /// given, so no working copy is read.
    fn flags_submit_filing() -> SubmitFiling {
        SubmitFiling {
            repo: Some("openSUSE/geectl".to_string()),
            head: Some("scarabeus_iv:main".to_string()),
            base: Some("main".to_string()),
            title: Some("Update foo".to_string()),
            ..Default::default()
        }
    }

    /// The head's fork: `scarabeus_iv/geectl`, a fork of the
    /// target. A `scarabeus_iv:main` head files from the fork of
    /// the target repo under the head owner — Gitea resolves an
    /// `owner:branch` head against `owner/<target-name>`, so the
    /// fork carries the target's name.
    fn flags_fork_json() -> String {
        let fork = fork_repo_json()
            .replace("\"name\": \"foo\"", "\"name\": \"geectl\"")
            .replace("scarabeus_iv/foo", "scarabeus_iv/geectl");
        assert!(fork.contains("\"full_name\": \"scarabeus_iv/geectl\""));
        fork
    }

    /// The head's fork under a renamed name: `scarabeus_iv/renamed`,
    /// a fork of the target — the derived `scarabeus_iv/geectl`
    /// does not exist, so the flags path must find the fork by its
    /// parent.
    fn flags_renamed_fork_json() -> String {
        let fork = fork_repo_json()
            .replace("\"name\": \"foo\"", "\"name\": \"renamed\"")
            .replace("scarabeus_iv/foo", "scarabeus_iv/renamed");
        assert!(fork.contains("\"full_name\": \"scarabeus_iv/renamed\""));
        assert!(fork.contains("\"full_name\": \"openSUSE/geectl\""));
        fork
    }

    /// The three reads a flags-only filing makes: the head's fork,
    /// the head branch on the fork, and the base branch on the
    /// target.
    fn flags_fork_gets(http: FakeHttp) -> FakeHttp {
        http.with_get(
            "https://src.opensuse.org/api/v1/repos/scarabeus_iv/geectl",
            &flags_fork_json(),
        )
        .with_get(
            "https://src.opensuse.org/api/v1/repos/scarabeus_iv/geectl/branches/main",
            &branch_json(
                "main",
                "e490820bfabf010f5f267335067a52757aca72af2f62b02e38dad0d43a50f7aa",
            ),
        )
        .with_get(
            "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/branches/main",
            &branch_json(
                "main",
                "e490820bfabf010f5f267335067a52757aca72af2f62b02e38dad0d43a50f7aa",
            ),
        )
    }

    #[test]
    fn submit_git_from_flags_dry_run_plans_without_filing() {
        let http = flags_fork_gets(FakeHttp::new());
        let gitea = gitea_client(&http);
        let outcome = act_client(None, Some(&gitea))
            .submit_git_from_flags(&flags_submit_filing(), &DryRun::new(true))
            .unwrap();
        assert_eq!(outcome.submitted, None);
        let SubmitTarget::Gitea {
            owner,
            repo,
            options,
        } = &outcome.target
        else {
            panic!("a flags-only filing must resolve a Gitea target");
        };
        assert_eq!(owner, "openSUSE");
        assert_eq!(repo, "geectl");
        assert_eq!(options.head, "scarabeus_iv:main");
        assert_eq!(options.base, "main");
        assert_eq!(options.title, "Update foo");
        assert!(http.post_calls().is_empty());
        assert_eq!(http.get_calls().len(), 3);
    }

    #[test]
    fn submit_git_from_flags_live_files() {
        let created = PR_JSON
            .replace("\"number\": 122", "\"number\": 123")
            .replace("\"ref\": \"change-review-state\"", "\"ref\": \"main\"")
            .replace(
                "\"label\": \"scarabeusiv:change-review-state\"",
                "\"label\": \"scarabeus_iv:main\"",
            )
            .replace(
                "\"full_name\": \"scarabeusiv/geectl\"",
                "\"full_name\": \"scarabeus_iv/geectl\"",
            );
        let http = flags_fork_gets(FakeHttp::new()).with_post(
            "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls",
            &created,
        );
        let gitea = gitea_client(&http);
        let outcome = act_client(None, Some(&gitea))
            .submit_git_from_flags(&flags_submit_filing(), &DryRun::new(false))
            .unwrap();
        assert_eq!(
            outcome.submitted,
            Some(Submitted {
                reference: PullRequestRef::Gitea {
                    owner: "openSUSE".to_string(),
                    repo: "geectl".to_string(),
                    number: 123,
                },
                superseded: vec![],
                provenance: Some(SubmittedProvenance {
                    source_repo: "scarabeus_iv/geectl".to_string(),
                    source_branch: "main".to_string(),
                    base_repo: "openSUSE/geectl".to_string(),
                    base_branch: "main".to_string(),
                    instance: "https://src.opensuse.org".to_string(),
                }),
                freshness: None,
            })
        );
        let SubmitTarget::Gitea {
            owner,
            repo,
            options,
        } = &outcome.target
        else {
            panic!("a flags-only filing must resolve a Gitea target");
        };
        assert_eq!(owner, "openSUSE");
        assert_eq!(repo, "geectl");
        assert_eq!(options.head, "scarabeus_iv:main");
        assert_eq!(options.base, "main");
        assert_eq!(options.title, "Update foo");
        assert_eq!(http.get_calls().len(), 3);
        let posts = http.post_calls();
        assert_eq!(posts.len(), 1);
        assert_eq!(
            posts[0].0,
            "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/pulls"
        );
        assert!(posts[0].1.contains("\"head\":\"scarabeus_iv:main\""));
        assert!(posts[0].1.contains("\"title\":\"Update foo\""));
    }

    #[test]
    fn submit_git_from_flags_refuses_a_bare_head() {
        let http = FakeHttp::new();
        let gitea = gitea_client(&http);
        let mut filing = flags_submit_filing();
        filing.head = Some("main".to_string());
        let err = act_client(None, Some(&gitea))
            .submit_git_from_flags(&filing, &DryRun::new(true))
            .expect_err("a bare --head without a working copy must fail closed");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("bare --head"));
        assert!(http.get_calls().is_empty());
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn submit_git_from_flags_refuses_a_head_whose_repo_is_not_a_fork() {
        let standalone = flags_fork_json().replace(
            "\"parent\": {\"owner\": {\"login\": \"openSUSE\"}, \"name\": \"geectl\", \"full_name\": \"openSUSE/geectl\"}",
            "\"parent\": null",
        );
        assert!(standalone.contains("\"parent\": null"));
        let http = FakeHttp::new().with_get(
            "https://src.opensuse.org/api/v1/repos/scarabeus_iv/geectl",
            &standalone,
        );
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .submit_git_from_flags(&flags_submit_filing(), &DryRun::new(true))
            .expect_err("a head from a repo that is not a fork must fail closed");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("not a fork"));
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn submit_git_from_flags_refuses_a_head_whose_repo_is_a_fork_of_another_target() {
        let other_parent = flags_fork_json().replace(
            "\"full_name\": \"openSUSE/geectl\"}",
            "\"full_name\": \"openSUSE/other\"}",
        );
        assert!(other_parent.contains("\"full_name\": \"openSUSE/other\""));
        let http = FakeHttp::new().with_get(
            "https://src.opensuse.org/api/v1/repos/scarabeus_iv/geectl",
            &other_parent,
        );
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .submit_git_from_flags(&flags_submit_filing(), &DryRun::new(true))
            .expect_err("a head from a fork of another repo must fail closed");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err
            .to_string()
            .contains("it is not the parent of the head repo"));
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn submit_git_from_flags_refuses_a_missing_base() {
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/scarabeus_iv/geectl",
                &flags_fork_json(),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/scarabeus_iv/geectl/branches/main",
                &branch_json(
                    "main",
                    "e490820bfabf010f5f267335067a52757aca72af2f62b02e38dad0d43a50f7aa",
                ),
            )
            .with_get_error(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/branches/main",
                ErrorKind::NotFound,
            );
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .submit_git_from_flags(&flags_submit_filing(), &DryRun::new(true))
            .expect_err("a base the target does not carry must fail closed");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err
            .to_string()
            .contains("does not exist on openSUSE/geectl"));
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn submit_git_from_flags_refuses_a_missing_head_branch() {
        let http = FakeHttp::new()
            .with_get(
                "https://src.opensuse.org/api/v1/repos/scarabeus_iv/geectl",
                &flags_fork_json(),
            )
            .with_get_error(
                "https://src.opensuse.org/api/v1/repos/scarabeus_iv/geectl/branches/main",
                ErrorKind::NotFound,
            );
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .submit_git_from_flags(&flags_submit_filing(), &DryRun::new(true))
            .expect_err("a head branch the fork does not carry must fail closed");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err
            .to_string()
            .contains("the head branch main does not exist on scarabeus_iv/geectl"));
        assert!(err.to_string().contains("push the head to the fork first"));
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn submit_git_from_flags_refuses_a_head_with_no_fork_of_the_target() {
        // The derived name 404s and the owner's repo list holds no
        // fork of the target under any name: the fork-first remedy
        // stands.
        let http = FakeHttp::new()
            .with_get_error(
                "https://src.opensuse.org/api/v1/repos/scarabeus_iv/geectl",
                ErrorKind::NotFound,
            )
            .with_get(
                "https://src.opensuse.org/api/v1/users/scarabeus_iv/repos?page=1&limit=50",
                "[]",
            );
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .submit_git_from_flags(&flags_submit_filing(), &DryRun::new(true))
            .expect_err("a head whose owner holds no fork of the target must fail closed");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("does not exist on this instance"));
        assert!(err.to_string().contains("fork openSUSE/geectl first"));
        assert!(http.post_calls().is_empty());
        assert_eq!(http.get_calls().len(), 2);
    }

    #[test]
    fn submit_git_from_flags_refuses_a_head_whose_owner_does_not_exist() {
        // The derived name 404s and the owner's repo list 404s too
        // (a typo'd owner holds no visible repos): the fork-first
        // remedy stands, not the raw list 404.
        let http = FakeHttp::new()
            .with_get_error(
                "https://src.opensuse.org/api/v1/repos/scarabeus_iv/geectl",
                ErrorKind::NotFound,
            )
            .with_get_error(
                "https://src.opensuse.org/api/v1/users/scarabeus_iv/repos?page=1&limit=50",
                ErrorKind::NotFound,
            );
        let gitea = gitea_client(&http);
        let err = act_client(None, Some(&gitea))
            .submit_git_from_flags(&flags_submit_filing(), &DryRun::new(true))
            .expect_err(
                "a head whose owner does not exist must fail closed with the fork-first remedy",
            );
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("does not exist on this instance"));
        assert!(err.to_string().contains("fork openSUSE/geectl first"));
        assert!(http.post_calls().is_empty());
        assert_eq!(http.get_calls().len(), 2);
    }

    #[test]
    fn submit_git_from_flags_files_from_a_renamed_fork_after_a_redirect() {
        // The derived name 301s — Gitea redirects a renamed repo to
        // its new name — and the list fallback resolves the fork
        // under its renamed name, like the 404 case.
        let http = FakeHttp::new()
            .with_get_error(
                "https://src.opensuse.org/api/v1/repos/scarabeus_iv/geectl",
                ErrorKind::Redirect,
            )
            .with_get(
                "https://src.opensuse.org/api/v1/users/scarabeus_iv/repos?page=1&limit=50",
                &format!("[{}]", flags_renamed_fork_json()),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/scarabeus_iv/renamed/branches/main",
                &branch_json(
                    "main",
                    "e490820bfabf010f5f267335067a52757aca72af2f62b02e38dad0d43a50f7aa",
                ),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/branches/main",
                &branch_json(
                    "main",
                    "e490820bfabf010f5f267335067a52757aca72af2f62b02e38dad0d43a50f7aa",
                ),
            );
        let gitea = gitea_client(&http);
        let outcome = act_client(None, Some(&gitea))
            .submit_git_from_flags(&flags_submit_filing(), &DryRun::new(true))
            .unwrap();
        assert_eq!(outcome.submitted, None);
        let SubmitTarget::Gitea {
            owner,
            repo,
            options,
        } = &outcome.target
        else {
            panic!("a flags-only filing from a renamed fork must resolve a Gitea target");
        };
        assert_eq!(owner, "openSUSE");
        assert_eq!(repo, "geectl");
        assert_eq!(options.head, "scarabeus_iv:main");
        assert_eq!(options.base, "main");
        assert!(http.post_calls().is_empty());
        assert_eq!(http.get_calls().len(), 4);
    }

    #[test]
    fn submit_git_from_flags_files_from_a_renamed_fork() {
        // The derived name 404s, but the owner's repo list holds
        // the fork under its renamed name: the filing reads the
        // head branch on the renamed fork and plans as usual.
        let http = FakeHttp::new()
            .with_get_error(
                "https://src.opensuse.org/api/v1/repos/scarabeus_iv/geectl",
                ErrorKind::NotFound,
            )
            .with_get(
                "https://src.opensuse.org/api/v1/users/scarabeus_iv/repos?page=1&limit=50",
                &format!("[{}]", flags_renamed_fork_json()),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/scarabeus_iv/renamed/branches/main",
                &branch_json(
                    "main",
                    "e490820bfabf010f5f267335067a52757aca72af2f62b02e38dad0d43a50f7aa",
                ),
            )
            .with_get(
                "https://src.opensuse.org/api/v1/repos/openSUSE/geectl/branches/main",
                &branch_json(
                    "main",
                    "e490820bfabf010f5f267335067a52757aca72af2f62b02e38dad0d43a50f7aa",
                ),
            );
        let gitea = gitea_client(&http);
        let outcome = act_client(None, Some(&gitea))
            .submit_git_from_flags(&flags_submit_filing(), &DryRun::new(true))
            .unwrap();
        assert_eq!(outcome.submitted, None);
        let SubmitTarget::Gitea {
            owner,
            repo,
            options,
        } = &outcome.target
        else {
            panic!("a flags-only filing from a renamed fork must resolve a Gitea target");
        };
        assert_eq!(owner, "openSUSE");
        assert_eq!(repo, "geectl");
        assert_eq!(options.head, "scarabeus_iv:main");
        assert_eq!(options.base, "main");
        assert!(http.post_calls().is_empty());
        assert_eq!(http.get_calls().len(), 4);
    }

    #[test]
    fn submit_git_from_flags_anonymous_fork_404_names_the_token() {
        let http = FakeHttp::new().with_get_error(
            "https://src.opensuse.org/api/v1/repos/scarabeus_iv/geectl",
            ErrorKind::NotFound,
        );
        let gitea = GiteaClient::with_base_planning(&http, "https://src.opensuse.org").unwrap();
        let err = act_client(None, Some(&gitea))
            .submit_git_from_flags(&flags_submit_filing(), &DryRun::new(true))
            .expect_err("an anonymous fork read that 404s must name the token");
        assert_eq!(err.kind(), ErrorKind::ConfigError);
        assert!(err
            .to_string()
            .contains("cannot verify the submit target without a Gitea token"));
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn submit_git_from_flags_live_without_a_token_fails_closed() {
        let http = FakeHttp::new();
        let gitea = GiteaClient::with_base_planning(&http, "https://src.opensuse.org").unwrap();
        let err = act_client(None, Some(&gitea))
            .submit_git_from_flags(&flags_submit_filing(), &DryRun::new(false))
            .expect_err("a live flags-only filing without a token must fail closed");
        assert_eq!(err.kind(), ErrorKind::ConfigError);
        assert!(err.to_string().contains("needs a Gitea token"));
        assert!(http.get_calls().is_empty());
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn submit_git_from_flags_refuses_a_malformed_repo_without_a_token() {
        // The token gate sits after the flag validation: a malformed
        // --repo with no token configured reports the flag, never
        // the missing token.
        let http = FakeHttp::new();
        let gitea = GiteaClient::with_base_planning(&http, "https://src.opensuse.org").unwrap();
        let mut filing = flags_submit_filing();
        filing.repo = Some("not-a-repo".to_string());
        let err = act_client(None, Some(&gitea))
            .submit_git_from_flags(&filing, &DryRun::new(false))
            .expect_err(
                "a malformed --repo without a token must report the flag, not the missing token",
            );
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("invalid Gitea repository"));
        assert!(http.get_calls().is_empty());
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn submit_git_from_flags_refuses_a_malformed_head_without_a_token() {
        // The head label validates before the token gate: a qualified
        // head with an empty branch and no token configured reports
        // the flag, never the missing token.
        let http = FakeHttp::new();
        let gitea = GiteaClient::with_base_planning(&http, "https://src.opensuse.org").unwrap();
        let mut filing = flags_submit_filing();
        filing.head = Some("scarabeus_iv:".to_string());
        let err = act_client(None, Some(&gitea))
            .submit_git_from_flags(&filing, &DryRun::new(false))
            .expect_err(
                "a malformed --head without a token must report the flag, not the missing token",
            );
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("expected owner:branch"));
        assert!(http.get_calls().is_empty());
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn submit_git_from_flags_refuses_a_head_with_two_colons() {
        // The head shape is exactly one `:`: a second colon names no
        // branch, so it reports the shape instead of reaching the
        // fork/branch verification, which would 404 on the branch.
        let http = FakeHttp::new();
        let gitea = GiteaClient::with_base_planning(&http, "https://src.opensuse.org").unwrap();
        let mut filing = flags_submit_filing();
        filing.head = Some("scarabeus_iv:feature:extra".to_string());
        let err = act_client(None, Some(&gitea))
            .submit_git_from_flags(&filing, &DryRun::new(false))
            .expect_err("a --head with two colons must report the shape, not 404");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("expected owner:branch"));
        assert!(http.get_calls().is_empty());
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn submit_git_from_flags_refuses_a_head_with_an_empty_owner() {
        // An empty owner names no fork, so it reports the shape
        // instead of reaching the fork verification, which would 404.
        let http = FakeHttp::new();
        let gitea = GiteaClient::with_base_planning(&http, "https://src.opensuse.org").unwrap();
        let mut filing = flags_submit_filing();
        filing.head = Some(":feature".to_string());
        let err = act_client(None, Some(&gitea))
            .submit_git_from_flags(&filing, &DryRun::new(false))
            .expect_err("a --head with an empty owner must report the shape, not 404");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("expected owner:branch"));
        assert!(http.get_calls().is_empty());
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn submit_git_from_flags_refuses_a_head_with_only_a_colon() {
        // A lone `:` is both empty sides at once, so it reports the
        // shape like each side does separately.
        let http = FakeHttp::new();
        let gitea = GiteaClient::with_base_planning(&http, "https://src.opensuse.org").unwrap();
        let mut filing = flags_submit_filing();
        filing.head = Some(":".to_string());
        let err = act_client(None, Some(&gitea))
            .submit_git_from_flags(&filing, &DryRun::new(false))
            .expect_err("a --head of only a colon must report the shape, not 404");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("expected owner:branch"));
        assert!(http.get_calls().is_empty());
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn submit_from_checkout_refuses_a_malformed_qualified_head() {
        // With a working copy a bare head is the current branch, but
        // an explicit qualified head is checked the same way as the
        // flags path: a malformed one reports the shape before any
        // network read, instead of failing later in phase two.
        let (_dir, wc) = git_submit_checkout();
        let http = FakeHttp::new();
        let gitea = gitea_client(&http);
        let mut filing = gitea_submit_filing();
        filing.head = Some("scarabeus_iv:main:extra".to_string());
        let err = act_client(None, Some(&gitea))
            .submit_from_checkout(&wc, &filing, Some("test-token"), None, &DryRun::new(true))
            .expect_err("a malformed qualified --head with a checkout must report the shape");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("expected owner:branch"));
        assert!(http.get_calls().is_empty());
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn submit_git_from_flags_refuses_a_malformed_base_without_a_token() {
        // The base branch name validates before the token gate too.
        let http = FakeHttp::new();
        let gitea = GiteaClient::with_base_planning(&http, "https://src.opensuse.org").unwrap();
        let mut filing = flags_submit_filing();
        filing.base = Some("bad branch".to_string());
        let err = act_client(None, Some(&gitea))
            .submit_git_from_flags(&filing, &DryRun::new(false))
            .expect_err(
                "a malformed --base without a token must report the flag, not the missing token",
            );
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("invalid git branch name"));
        assert!(http.get_calls().is_empty());
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn submit_git_from_flags_refuses_missing_flags() {
        let http = FakeHttp::new();
        let gitea = gitea_client(&http);
        let cases = [
            (
                "--repo",
                SubmitFiling {
                    repo: None,
                    ..flags_submit_filing()
                },
            ),
            (
                "--head",
                SubmitFiling {
                    head: None,
                    ..flags_submit_filing()
                },
            ),
            (
                "--base",
                SubmitFiling {
                    base: None,
                    ..flags_submit_filing()
                },
            ),
        ];
        for (flag, filing) in cases {
            let err = act_client(None, Some(&gitea))
                .submit_git_from_flags(&filing, &DryRun::new(true))
                .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidInput);
            assert!(err.to_string().contains(flag));
            assert!(err.to_string().contains("without a working copy"));
        }
        assert!(http.get_calls().is_empty());
        assert!(http.post_calls().is_empty());
    }
}
