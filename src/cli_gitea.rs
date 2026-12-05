//! `gitea` — the Gitea command group: repository and branch reads
//! plus the repo mutations.
//!
//! Thin over `GiteaClient` like the OBS groups are over `ObsClient`:
//! the flags mirror the library parameters, the JSON payload carries
//! the typed values, and the text renderer prints the same values in
//! a human-readable form.
//!
//! A dry-run preview needs no token: the planning client reads
//! public repositories unauthenticated, and a live run fails closed
//! without a Bearer <redacted> (`GEECTL_GITEA_TOKEN` or
//! `GEECTL_GITEA_TOKEN_FILE`). A half-configured or malformed token
//! fails in dry-run too — the resolution is the same in both modes.
//! Per-instance Gitea credentials (one token per configured Gitea
//! instance, on the alias model): the host stays configured and
//! `--instance` selects the alias token.
//!
//! The `branch` composite (Gitea fork + OBS `cmd=fork`, library
//! `GiteaClient::branch`) is exposed as `branch create`: the
//! `branch` group's composite leaf, which also copies the source
//! project's repositories into the test project. The Gitea half
//! stays `repo-fork` here.
//!
//! Coordinate header (design rule 1):
//! every text rendering opens with one header line echoing the query
//! coordinates (`owner: … repo: …`, `repo: owner/name`), except the
//! content commands `branch-head`, whose text IS the bare SHA, and
//! `raw-file`, whose text IS the file content.
//! Tables stay as designed.
//!
//! Documented omissions (not gaps): `repo-list` and `repo-search`
//! text carry no clone URLs (identifiers stay; the URLs are in the
//! JSON payload), no fork parent (the parent is in the JSON
//! payload), and no description (long free text, in the JSON
//! payload); `branch-list` text carries the full head SHA (the
//! sync-verification primitive) but no commit message (long free
//! text); `repo-get` text carries no description or website (long
//! free text) and `repo-create` text carries no description (long
//! free text); `repo-get` text carries the push permission when the
//! server sent permissions, while admin and pull stay JSON-only.
//! The JSON payload remains the complete record in every case.

use crate::auth::{url_for_alias, Credentials, EnvGiteaAuth};
use crate::cli_pull_request::payload_json;
use crate::cli_request::add_plan;
use crate::config::{self, DEFAULT_GITEA_URL};
use crate::debug::{strip_terminal_controls_marked, Debug};
use crate::error::{ErrorKind, GeectlError};
use crate::gitea::{
    parse_gitea_repo, parse_scmsync_url, require_credentials_for_url, validate_gitea_name,
    write_permission_denied, CleanupForkEntry, CleanupForkOutcome, CleanupForksResult,
    ForkRepoOptions, GiteaBranch, GiteaClient, GiteaCommitStatus, GiteaOwner, GiteaRepository,
    GiteaTeam, GiteaTree, GiteaTreeEntry, GiteaUser, MaintainerInfo, Maintainership,
    PoolResolution, RepoCreateFromTemplateOptions, RepoCreateOptions, ShippedHistoryGuardBypass,
    POOL_ORG,
};
use crate::http::{HttpClient, Timeout, UreqClient};
use crate::obs::request::PROJECT_FORK_NO_HOME_PACKAGE_REASON;
use crate::obs::DryRun;
use crate::obs::{
    package_show_url, CreatePackageOptions, MaintenanceBranchOptions, ObsClient, ResultsQuery,
    FACTORY_PROJECT,
};
use crate::obs_name::valid_obs_name;
use crate::pull_request::{build_comment_body, PullRequestClient, PullRequestRef, ReviewComment};
use crate::url::normalize_authority;
use clap::{Args, Subcommand};
use serde_json::{json, Value};

/// The `gitea` subcommands. Names are the library operation names
/// in kebab-case, grouped under the top-level noun.
#[derive(Debug, Subcommand)]
pub enum GiteaCommand {
    /// Show a repository: owner, default branch, privacy, clone URLs,
    /// and the token owner's permissions.
    RepoGet {
        /// The repository owner.
        owner: String,
        /// The repository name.
        repo: String,
    },
    /// List repositories: the token owner's own repos, one user's
    /// repos with `--owner`, one organization's with `--org`, or both
    /// (the user's first, then the organization's).
    RepoList(RepoListArgs),
    /// Search repositories across the instance by keyword: the
    /// keyword matches the name and the description. The Gitea
    /// counterpart of `remote search-packages` / `remote
    /// search-projects`.
    RepoSearch {
        /// The search keyword.
        query: String,
    },
    /// Show the token owner: the login, full name, and email the
    /// configured Gitea token belongs to — token-owner-only, no
    /// login is accepted. `whois` is an alias: the same identity
    /// read as `remote whois` with no login.
    #[command(visible_alias = "whois")]
    Whoami,
    /// Create a repository under the token owner's account. A
    /// mutation: dry-run is the default (only the plan is printed);
    /// `--live` performs the creation.
    RepoCreate(RepoCreateArgs),
    /// Delete a repository. A mutation: dry-run is the default (only
    /// the plan is printed); `--live` performs the deletion. The
    /// library refuses without `--force`, even live. Two guards
    /// refuse with or without `--force`: the product ship status
    /// guard refuses a pool repo while its package is still in
    /// openSUSE:Factory or shipped on a maintained product, and a
    /// repo that is the scmsync source for a package that is a devel
    /// source for Factory, in Factory, or shipped in a product; the
    /// release branches guard refuses a pool repo that still carries
    /// release branches. Retire the release branches and drop the
    /// package from Factory and every maintained product first, or
    /// pass `--i-know-this-destroys-shipped-history` to acknowledge
    /// the deletion destroys shipped history.
    RepoDelete {
        /// The repository owner.
        owner: String,
        /// The repository name.
        repo: String,
        /// Confirm the deletion.
        #[arg(long)]
        force: bool,
        /// Acknowledge the deletion destroys shipped history: the
        /// deliberate override for the pool-repo deletion guard.
        /// `--force` alone never bypasses the guard; this flag is
        /// the separate acknowledgment that the deletion destroys
        /// shipped history / the audit trail.
        #[arg(long = "i-know-this-destroys-shipped-history")]
        destroy_shipped_history: bool,
    },
    /// Fork a repository into the token owner's account (or an
    /// organization with `--organization`). A mutation: dry-run is
    /// the default (only the plan is printed); `--live` performs
    /// the fork.
    RepoFork(RepoForkArgs),
    /// List the branches of a repository.
    BranchList {
        /// The repository owner.
        owner: String,
        /// The repository name.
        repo: String,
    },
    /// Show one branch: name, head commit, protection.
    BranchGet {
        /// The repository owner.
        owner: String,
        /// The repository name.
        repo: String,
        /// The branch name.
        branch: String,
    },
    /// Print the head commit SHA of a branch. Content command: the
    /// text IS the SHA, with no header.
    BranchHead {
        /// The repository owner.
        owner: String,
        /// The repository name.
        repo: String,
        /// The branch name.
        branch: String,
    },
    /// Create a branch on a repository, from a source branch —
    /// the release-branch cut (`factory`, `slfo-*`) on a pool
    /// repo. A mutation: dry-run is the default (only the plan
    /// is printed); `--live` performs the creation. `--from`
    /// names the source branch; the repo's default branch when
    /// omitted. A missing source branch is an error naming it,
    /// and a branch of the target name already existing is a
    /// refusal naming it.
    BranchCreate {
        /// The repository owner.
        owner: String,
        /// The repository name.
        repo: String,
        /// The branch name to create.
        branch: String,
        /// The source branch; the default branch when omitted.
        #[arg(long)]
        from: Option<String>,
    },
    /// Resolve a package + a Leap release to the pool repo and
    /// branch it lives on: the repo is always `pool/<package>`,
    /// and the branch is the release's codestream branch
    /// (Leap 16.0 lives on `slfo-1.2`, Leap 16.1 on `slfo-1.3`),
    /// verified to exist on the pool repo. A codestream or
    /// `factory` name is its own branch. A release with no
    /// branch on the repo is an error naming the branches the
    /// repo does carry.
    PoolResolve {
        /// The package to resolve.
        package: String,
        /// The release: a Leap release (`leap-16.0`, `leap-16.1`)
        /// or a codestream branch (`slfo-1.2`, `factory`).
        release: String,
    },
    /// Create a package from the pool template: generate the pool
    /// repository from the template (with its Git Content files),
    /// create the OBS package tracking it, and verify the package
    /// reports as git-backed. A mutation: dry-run is the default
    /// (only the plan is printed); `--live` performs the creation.
    /// The repository lands in the pool org (`--org` says
    /// otherwise) and the OBS package tracks the new repository's
    /// default branch — the template's default branch, read back
    /// from the created repository. The OBS sync lands
    /// asynchronously: the leaf does not wait for it; verify with
    /// `remote package-scmsync`.
    PoolCreate(PoolCreateArgs),
    /// Print one file from a repository verbatim. Content
    /// command: the text IS the file content, with no header.
    /// `--ref` reads from a branch, tag, or commit instead of
    /// the default branch. A missing file is `NotFound`, never
    /// empty content — the 404 is the existence answer.
    RawFile {
        /// The repository owner.
        owner: String,
        /// The repository name.
        repo: String,
        /// The file path inside the repository.
        path: String,
        /// The branch, tag, or commit to read from; the default branch when omitted.
        #[arg(long = "ref")]
        git_ref: Option<String>,
    },
    /// List a repository tree: the entries at a commit or tree
    /// SHA, and the tree's own SHA — the stable identity of the
    /// tree contents. `--recursive` lists the whole tree; without
    /// it only the top level. A truncated recursive listing still
    /// carries the exact tree SHA.
    RepoTree {
        /// The repository owner.
        owner: String,
        /// The repository name.
        repo: String,
        /// The commit or tree SHA to list.
        sha: String,
        /// List the whole tree, not just the top level.
        #[arg(long)]
        recursive: bool,
    },
    /// List a commit's statuses: the CI states reported for that commit.
    CommitStatuses {
        /// The repository owner.
        owner: String,
        /// The repository name.
        repo: String,
        /// The commit SHA.
        sha: String,
    },
    /// Show the maintainers recorded in a git project's
    /// `_maintainership.json`: the project maintainers and the
    /// per-package maintainers. The git-side counterpart of `remote
    /// maintainers`, read from the repo's default branch.
    Maintainers {
        /// The repository owner.
        owner: String,
        /// The repository name.
        repo: String,
    },
    /// List the teams of an organization: id, name, description,
    /// and permission. The name-to-id read a consumer uses before
    /// resolving a team review ask to its members.
    TeamList {
        /// The organization whose teams to list.
        #[arg(long)]
        org: String,
    },
    /// List the members of a team by its numeric id: the logins
    /// the membership read resolves a team review ask to.
    TeamListMembers {
        /// The team's numeric id.
        id: i64,
    },
    /// Show one team member by team id and login: the read
    /// succeeds only when the login is a member, so it proves
    /// one identity holds a team review ask.
    TeamMemberGet {
        /// The team's numeric id.
        id: i64,
        /// The member's login.
        user: String,
    },
    /// List obsolete Gitea forks and their OBS home test projects,
    /// and delete them. A mutation: dry-run is the default (only the
    /// plan is printed); `--live` performs the deletion. A project
    /// is deleted only when its description marker names a fork that
    /// no longer exists on Gitea; every other project is listed and
    /// left in place.
    CleanupForks {
        /// The OBS user whose `home:<user>:branches:*` projects are
        /// listed; defaults to the OBS credential username.
        #[arg(long)]
        user: Option<String>,
    },
    /// Post the build-link comment on a Gitea pull request: the
    /// OBS build results for the test project and package, as a
    /// link plus a one-line per-instance summary. The comment is
    /// posted once, on PR opening; there is no polling, no live
    /// update, and no edit. Dry-run by default; mutates only
    /// with `--live`.
    BuildComment(BuildCommentArgs),
}

impl GiteaCommand {
    /// Whether the command is an act (a mutation): only a dry-run
    /// act plans without a token. Exhaustive — a new variant must
    /// be classified here, so it cannot silently misclassify as a
    /// read and build the strict client in dry-run.
    fn is_act(&self) -> bool {
        match self {
            GiteaCommand::RepoCreate(_)
            | GiteaCommand::RepoDelete { .. }
            | GiteaCommand::RepoFork(_)
            | GiteaCommand::CleanupForks { .. }
            | GiteaCommand::PoolCreate(_)
            | GiteaCommand::BranchCreate { .. }
            | GiteaCommand::BuildComment(_) => true,
            GiteaCommand::RepoGet { .. }
            | GiteaCommand::RepoList(_)
            | GiteaCommand::RepoSearch { .. }
            | GiteaCommand::Whoami
            | GiteaCommand::BranchList { .. }
            | GiteaCommand::BranchGet { .. }
            | GiteaCommand::BranchHead { .. }
            | GiteaCommand::PoolResolve { .. }
            | GiteaCommand::RawFile { .. }
            | GiteaCommand::CommitStatuses { .. }
            | GiteaCommand::Maintainers { .. }
            | GiteaCommand::RepoTree { .. }
            | GiteaCommand::TeamList { .. }
            | GiteaCommand::TeamListMembers { .. }
            | GiteaCommand::TeamMemberGet { .. } => false,
        }
    }
}

/// Arguments for `gitea repo-list`.
#[derive(Debug, Args)]
pub struct RepoListArgs {
    /// List this user's repositories instead of the token owner's.
    #[arg(long)]
    owner: Option<String>,
    /// List this organization's repositories instead of (or, with
    /// `--owner`, after) the user's.
    #[arg(long)]
    org: Option<String>,
}

/// Arguments for `gitea repo-create`.
#[derive(Debug, Args)]
pub struct RepoCreateArgs {
    /// The repository name.
    name: String,
    /// Create a private repository; public by default.
    #[arg(long)]
    private: bool,
    /// A short description.
    #[arg(long)]
    description: Option<String>,
    /// The default branch; the server default when unset.
    #[arg(long)]
    default_branch: Option<String>,
    /// Create the repository in this organization instead of
    /// under the token owner's account.
    #[arg(long)]
    org: Option<String>,
}

/// Arguments for `gitea pool-create`.
#[derive(Debug, Args)]
pub struct PoolCreateArgs {
    /// The package to create: the pool repository is
    /// `pool/<package>` (or `<org>/<package>` with `--org`), and
    /// the OBS package carries the same name.
    package: String,
    /// The OBS project to create the package in.
    #[arg(long)]
    project: String,
    /// The package title.
    #[arg(long)]
    title: String,
    /// The package description.
    #[arg(long)]
    description: String,
    /// The organization the new repository is created in; the
    /// pool org when unset.
    #[arg(long)]
    org: Option<String>,
    /// The template repository, as `owner/repo`; the pool
    /// template when unset.
    #[arg(long)]
    template: Option<String>,
}

/// Arguments for `gitea repo-fork`.
#[derive(Debug, Args)]
pub struct RepoForkArgs {
    /// The repository owner.
    owner: String,
    /// The repository name.
    repo: String,
    /// Name for the fork; defaults to the source repo name.
    #[arg(long)]
    new_name: Option<String>,
    /// Organization to fork into; defaults to the token owner's
    /// account.
    #[arg(long)]
    organization: Option<String>,
}

/// Arguments for `gitea build-comment`.
#[derive(Debug, Args)]
pub struct BuildCommentArgs {
    /// The pull-request handle: `gitea:<owner>/<repo>#<number>`.
    /// An OBS handle is refused: the build link belongs on the
    /// Gitea pull request.
    reference: String,
    /// The test project the build results are read from.
    #[arg(long)]
    project: String,
    /// The package in the test project.
    #[arg(long)]
    package: String,
}

/// Run a `gitea` command, returning the JSON payload and its text
/// rendering.
pub fn run_gitea(
    command: GiteaCommand,
    debug: &Debug,
    live: bool,
    instance: Option<&str>,
) -> Result<(Value, String), GeectlError> {
    // build-comment refuses an OBS ref before any credential
    // resolution, like it did under pull-request: the build link
    // belongs on a Gitea pull request, and the library refuses
    // again as enforcement.
    if let GiteaCommand::BuildComment(args) = &command {
        let reference: PullRequestRef = args.reference.parse()?;
        if let PullRequestRef::Obs(id) = &reference {
            return Err(GeectlError::new(
                ErrorKind::UnsupportedFlagForBackend,
                format!(
                    "build-comment posts the build link on a Gitea pull request; {id} is an OBS submit request"
                ),
            ));
        }
    }
    let http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
    // Reads are always live: they need the token, so they never
    // build the planning client — only a dry-run act plans without
    // one (see `gitea_client` and `GiteaCommand::is_act`).
    let client_live = live || !command.is_act();
    let client = gitea_client(&http, debug, instance, client_live)?;
    let dry_run = DryRun::new(!live).with_debug(debug.clone());
    match command {
        GiteaCommand::BuildComment(args) => {
            let reference: PullRequestRef = args.reference.parse()?;
            let (base, instances) = crate::cli_build::obs_endpoint(instance)?;
            // The link forms before the results read: a
            // non-production host fails before any network.
            let link = package_show_url(&args.project, &args.package, &base)?;
            let query = ResultsQuery {
                package: Some(args.package.clone()),
                ..Default::default()
            };
            let outcomes = crate::cli_build::read_results_across_instances(
                &http,
                debug,
                &base,
                &instances,
                &args.project,
                &query,
                instance,
            )?;
            let body = build_comment_body(&args.project, &args.package, &link, &outcomes);
            let pr_client = PullRequestClient::new(None, Some(&client));
            let comment = pr_client.build_comment(
                &reference,
                &args.project,
                &args.package,
                &link,
                &outcomes,
                &dry_run,
            )?;
            Ok((
                build_comment_payload(
                    &reference,
                    &args.project,
                    &args.package,
                    &link,
                    &comment,
                    &dry_run,
                )?,
                build_comment_text(
                    &reference,
                    &args.project,
                    &args.package,
                    &comment,
                    &body,
                    &dry_run,
                ),
            ))
        }
        GiteaCommand::RepoGet { owner, repo } => {
            let repository = client.repo_get(&owner, &repo)?;
            let payload = gitea_repository_json(&repository);
            Ok((payload, render_repository(&repository)))
        }
        GiteaCommand::RepoList(args) => {
            let repos = client.repo_list(args.owner.as_deref(), args.org.as_deref())?;
            let payload = json!({
                "owner": args.owner,
                "org": args.org,
                "repositories": repos.iter().map(gitea_repository_json).collect::<Vec<_>>(),
            });
            Ok((
                payload,
                with_header(&repo_list_header(&args), render_repositories(&repos)),
            ))
        }
        GiteaCommand::RepoSearch { query } => {
            let repos = client.repo_search(&query)?;
            let payload = json!({
                "query": query,
                "repositories": repos.iter().map(gitea_repository_json).collect::<Vec<_>>(),
            });
            Ok((
                payload,
                with_header(&repo_search_header(&query), render_repositories(&repos)),
            ))
        }
        GiteaCommand::Whoami => {
            let user = client.whoami()?;
            let payload = json!({
                "login": user.login,
                "full_name": user.full_name,
                "email": user.email,
            });
            Ok((payload, render_whoami(&user)))
        }
        GiteaCommand::RepoCreate(args) => {
            let options = RepoCreateOptions {
                private: args.private,
                description: args.description.clone(),
                default_branch: args.default_branch.clone(),
                org: args.org.clone(),
            };
            let created = client.repo_create(&args.name, &options, &dry_run)?;
            let payload = json!({
                "name": args.name,
                "private": args.private,
                "description": args.description,
                "default_branch": args.default_branch,
                "org": args.org,
                "repository": created.as_ref().map(gitea_repository_json),
            });
            let target = match &args.org {
                Some(org) => format!("{org}/{}", args.name),
                None => args.name.clone(),
            };
            let result_line = repo_create_result_line(
                created.as_ref(),
                &args.name,
                args.private,
                &args.default_branch,
                &args.org,
            );
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(mutation_result(
                payload,
                format!("repo: {target}"),
                result_line,
                dry_run.enabled(),
                plan,
            ))
        }
        GiteaCommand::RepoDelete {
            owner,
            repo,
            force,
            destroy_shipped_history,
        } => {
            let bypass = ShippedHistoryGuardBypass::from_flag(destroy_shipped_history);
            // The OBS-side deletion guards: on the production
            // instance, a pool repo whose package is still in
            // Factory or in a maintained instance is refused, and
            // a repo that is the scmsync source for a package that
            // is a devel source for Factory, in Factory, or
            // shipped in a product is refused. Live only — a
            // dry-run plan deletes nothing, so it runs no guard —
            // and only with force, since without it `repo_delete`
            // refuses before deleting and there is nothing to
            // guard. The git-side branch check lives in
            // `repo_delete`. The owner comparison is
            // case-insensitive (Gitea resolves `Pool/<package>` to
            // the pool repo), and the OBS reads use the canonical
            // repo name and clone URL from `repo_get`, so a
            // case-variant name reads the right package and a
            // missing repo is NotFound, not a guard refusal. The
            // guards read production OBS only: the Gitea host
            // never moves with `--instance` (account-only), so
            // the flag must not redirect the OBS reads to
            // another instance — a staging absence would read
            // as 'not shipped'. The production check normalizes
            // the base the way the scmsync host check does, so a
            // non-canonical but equivalent base still matches.
            if !dry_run.enabled() && force && is_production_gitea_base(client.base()) {
                let existing = client.repo_get(&owner, &repo)?;
                let obs = obs_client_for_delete(&http, debug)?;
                if owner.eq_ignore_ascii_case("pool") {
                    refuse_pool_repo_delete_if_shipped(&obs, &existing.name, bypass)?;
                }
                refuse_delete_of_scmsync_source_repo(
                    &obs,
                    &existing.clone_url,
                    &existing.owner.login,
                    &existing.name,
                    bypass,
                )?;
            }
            let deleted = client.repo_delete(&owner, &repo, force, bypass, &dry_run)?;
            let payload = json!({
                "owner": owner,
                "repo": repo,
                "force": force,
                "destroy_shipped_history": destroy_shipped_history,
                "deleted": deleted,
            });
            let result_line = match &deleted {
                Some(name) => format!("deleted repository {owner}/{name}"),
                None => format!("dry-run: would delete repository {owner}/{repo}"),
            };
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(mutation_result(
                payload,
                format!("owner: {owner} repo: {repo}"),
                result_line,
                dry_run.enabled(),
                plan,
            ))
        }
        GiteaCommand::RepoFork(args) => {
            let options = ForkRepoOptions {
                new_name: args.new_name.clone(),
                organization: args.organization.clone(),
            };
            let forked = client.fork_repo(&args.owner, &args.repo, &options, &dry_run)?;
            let payload = json!({
                "owner": args.owner,
                "repo": args.repo,
                "new_name": args.new_name,
                "organization": args.organization,
                "repository": forked.as_ref().map(gitea_repository_json),
            });
            let result_line = repo_fork_result_line(forked.as_ref(), &args.owner, &args.repo);
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(mutation_result(
                payload,
                format!("owner: {} repo: {}", args.owner, args.repo),
                result_line,
                dry_run.enabled(),
                plan,
            ))
        }
        GiteaCommand::BranchList { owner, repo } => {
            let branches = client.branch_list(&owner, &repo)?;
            let payload = json!({
                "owner": owner,
                "repo": repo,
                "branches": branches.iter().map(gitea_branch_json).collect::<Vec<_>>(),
            });
            Ok((
                payload,
                with_header(
                    &format!("owner: {owner} repo: {repo}"),
                    render_branches(&branches),
                ),
            ))
        }
        GiteaCommand::BranchGet {
            owner,
            repo,
            branch,
        } => {
            let branch = client.branch_get(&owner, &repo, &branch)?;
            let payload = gitea_branch_json(&branch);
            Ok((
                payload,
                with_header(
                    &format!("owner: {owner} repo: {repo}"),
                    render_branch(&branch),
                ),
            ))
        }
        GiteaCommand::BranchHead {
            owner,
            repo,
            branch,
        } => {
            let head = client.branch_head(&owner, &repo, &branch)?;
            let payload = json!({
                "owner": owner,
                "repo": repo,
                "branch": branch,
                "head": head,
            });
            // Content command: the text IS the SHA.
            Ok((payload, head))
        }
        GiteaCommand::BranchCreate {
            owner,
            repo,
            branch,
            from,
        } => {
            let created =
                client.branch_create(&owner, &repo, &branch, from.as_deref(), &dry_run)?;
            let payload = json!({
                "owner": owner,
                "repo": repo,
                "branch": branch,
                "from": from,
                "created": created.as_ref().map(gitea_branch_json),
            });
            let result_line = match &created {
                Some(created) => format!(
                    "created branch {owner}/{repo}@{} at {}",
                    created.name, created.commit.id
                ),
                None => format!("dry-run: would create branch {branch} on {owner}/{repo}"),
            };
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(mutation_result(
                payload,
                format!("owner: {owner} repo: {repo}"),
                result_line,
                dry_run.enabled(),
                plan,
            ))
        }
        GiteaCommand::PoolResolve { package, release } => {
            let resolved = client.pool_resolve(&package, &release)?;
            let payload = pool_resolution_json(&package, &release, &resolved);
            Ok((
                payload,
                with_header(
                    &format!("package: {package} release: {release}"),
                    render_pool_resolution(&resolved),
                ),
            ))
        }
        GiteaCommand::PoolCreate(args) => {
            let obs = obs_client(&http, debug, live, instance)?;
            pool_create(&client, &obs, &args, &dry_run)
        }
        GiteaCommand::RawFile {
            owner,
            repo,
            path,
            git_ref,
        } => {
            let content = client.raw_file(&owner, &repo, &path, git_ref.as_deref())?;
            let payload = json!({
                "owner": owner,
                "repo": repo,
                "path": path,
                "ref": git_ref,
                "content": content,
            });
            // Content command: the text IS the file content.
            Ok((payload, content))
        }
        GiteaCommand::RepoTree {
            owner,
            repo,
            sha,
            recursive,
        } => {
            let tree = client.repo_tree(&owner, &repo, &sha, recursive)?;
            let payload = json!({
                "owner": owner,
                "repo": repo,
                "sha": sha,
                "tree_sha": tree.sha,
                "truncated": tree.truncated,
                "recursive": recursive,
                "entries": tree
                    .entries
                    .iter()
                    .map(gitea_tree_entry_json)
                    .collect::<Vec<_>>(),
            });
            Ok((
                payload,
                with_header(&format!("owner: {owner} repo: {repo}"), render_tree(&tree)),
            ))
        }
        GiteaCommand::CommitStatuses { owner, repo, sha } => {
            let statuses = client.commit_statuses(&owner, &repo, &sha)?;
            let payload = json!({
                "owner": owner,
                "repo": repo,
                "sha": sha,
                "statuses": statuses.iter().map(commit_status_json).collect::<Vec<_>>(),
            });
            Ok((
                payload,
                with_header(
                    &format!("owner: {owner} repo: {repo} commit: {sha}"),
                    render_commit_statuses(&statuses),
                ),
            ))
        }
        GiteaCommand::Maintainers { owner, repo } => {
            let maintainership = client.maintainership(&owner, &repo)?;
            Ok(maintainers_result(&owner, &repo, &maintainership))
        }
        GiteaCommand::TeamList { org } => {
            let teams = client.team_list(&org)?;
            Ok(team_list_result(&org, &teams))
        }
        GiteaCommand::TeamListMembers { id } => {
            let members = client.team_list_members(id)?;
            Ok(team_members_result(id, &members))
        }
        GiteaCommand::TeamMemberGet { id, user } => {
            let member = client.team_member_get(id, &user)?;
            Ok(team_member_result(id, &member))
        }
        GiteaCommand::CleanupForks { user } => {
            let result = crate::cli_request::with_client(debug, false, instance, |obs| {
                client.cleanup_forks(obs, user.as_deref(), &dry_run)
            })?;
            let mut payload = cleanup_forks_json(&result, &dry_run);
            crate::cli_request::add_plan(&mut payload, &dry_run);
            let mut text = cleanup_forks_text(&result, &dry_run);
            if dry_run.enabled() {
                for line in dry_run.plan() {
                    text.push('\n');
                    text.push_str(&line);
                }
            }
            Ok((payload, text))
        }
    }
}

/// The `cleanup-forks` result as JSON: the user, one entry per home
/// branch project, and `dry_run`.
fn cleanup_forks_json(result: &CleanupForksResult, dry_run: &DryRun) -> Value {
    json!({
        "user": result.user,
        "dry_run": dry_run.enabled(),
        "projects": result
            .projects
            .iter()
            .map(cleanup_fork_entry_json)
            .collect::<Vec<_>>(),
    })
}

/// One `cleanup-forks` entry as JSON: the project, the marker's
/// target package when one parsed, the outcome, the fork when the
/// outcome names one, the reason when the outcome carries one, and
/// the two cleanup steps when the fork was deleted.
fn cleanup_fork_entry_json(entry: &CleanupForkEntry) -> Value {
    let (outcome, fork, reason, fork_obsolete, package_step, project_step) = match &entry.outcome {
        CleanupForkOutcome::Live { fork } => ("live", Some(fork.as_str()), None, None, None, None),
        CleanupForkOutcome::Deleted { package, project } => {
            ("deleted", None, None, None, Some(package), Some(project))
        }
        CleanupForkOutcome::Unmarked => ("unmarked", None, None, None, None, None),
        CleanupForkOutcome::Unparsable { reason } => {
            ("unparsable", None, Some(reason.as_str()), None, None, None)
        }
        CleanupForkOutcome::Mismatch { reason } => {
            ("mismatch", None, Some(reason.as_str()), None, None, None)
        }
        CleanupForkOutcome::ProjectFork {
            fork,
            fork_obsolete,
        } => (
            "project_fork",
            Some(fork.as_str()),
            Some(PROJECT_FORK_NO_HOME_PACKAGE_REASON),
            Some(*fork_obsolete),
            None,
            None,
        ),
        CleanupForkOutcome::ForkCheckFailed { reason } => (
            "fork_check_failed",
            None,
            Some(reason.as_str()),
            None,
            None,
            None,
        ),
        CleanupForkOutcome::MetaFailed { reason } => {
            ("meta_failed", None, Some(reason.as_str()), None, None, None)
        }
    };
    json!({
        "project": entry.project,
        "package": entry.package,
        "outcome": outcome,
        "fork": fork,
        "reason": reason,
        "fork_obsolete": fork_obsolete,
        "package_cleanup": package_step.map(crate::cli_request::cleanup_step_json),
        "project_cleanup": project_step.map(crate::cli_request::cleanup_step_json),
    })
}

/// The `cleanup-forks` result as text: one header line echoing the
/// user, then one line per home branch project.
fn cleanup_forks_text(result: &CleanupForksResult, dry_run: &DryRun) -> String {
    let body = if result.projects.is_empty() {
        "no home branch projects".to_string()
    } else {
        result
            .projects
            .iter()
            .map(|entry| cleanup_fork_entry_line(entry, dry_run))
            .collect::<Vec<_>>()
            .join("\n")
    };
    with_header(&format!("user: {}", result.user), body)
}

/// One `cleanup-forks` entry as a text line.
fn cleanup_fork_entry_line(entry: &CleanupForkEntry, dry_run: &DryRun) -> String {
    match &entry.outcome {
        CleanupForkOutcome::Live { fork } => {
            format!("{}: fork {fork} still exists; kept", entry.project)
        }
        CleanupForkOutcome::Deleted { package, project } => {
            crate::cli_request::branch_cleanup_line(
                &entry.project,
                entry.package.as_deref().unwrap_or("?"),
                package,
                project,
                dry_run,
            )
        }
        CleanupForkOutcome::Unmarked => {
            format!("{}: no geectl branch marker; left in place", entry.project)
        }
        CleanupForkOutcome::Unparsable { reason } => {
            format!(
                "{}: unparsable geectl branch marker: {reason}; left in place",
                entry.project
            )
        }
        CleanupForkOutcome::Mismatch { reason } => {
            format!(
                "{}: marker names another target: {reason}; left in place",
                entry.project
            )
        }
        CleanupForkOutcome::ProjectFork {
            fork,
            fork_obsolete,
        } => {
            if *fork_obsolete {
                format!(
                    "{}: project fork {fork} is obsolete; delete its packages by hand",
                    entry.project
                )
            } else {
                format!(
                    "{}: project fork {fork} still exists; left in place",
                    entry.project
                )
            }
        }
        CleanupForkOutcome::ForkCheckFailed { reason } => {
            format!(
                "{}: could not check the fork: {reason}; left in place",
                entry.project
            )
        }
        CleanupForkOutcome::MetaFailed { reason } => {
            format!(
                "{}: could not read the project meta: {reason}; left in place",
                entry.project
            )
        }
    }
}

/// Whether a Gitea base URL names the production instance
/// (`DEFAULT_GITEA_URL`): the authorities are normalized the
/// same way the scmsync host check does — userinfo and the
/// scheme's default port stripped, compared
/// case-insensitively — so a non-canonical but equivalent base
/// (`https://SRC.OPENSUSE.ORG`,
/// `https://src.opensuse.org:443`) still matches, and any
/// other host never does.
fn is_production_gitea_base(base: &str) -> bool {
    let scheme = if base.starts_with("https://") {
        "https"
    } else {
        "http"
    };
    let authority = base
        .strip_prefix("https://")
        .or_else(|| base.strip_prefix("http://"))
        .unwrap_or(base);
    // A base is a host, not a path: anything after the first `/`
    // is not part of the authority.
    let authority = match authority.split_once('/') {
        Some((host, _)) => host,
        None => authority,
    };
    let default_authority = DEFAULT_GITEA_URL
        .strip_prefix("https://")
        .or_else(|| DEFAULT_GITEA_URL.strip_prefix("http://"))
        .unwrap_or(DEFAULT_GITEA_URL);
    normalize_authority(authority, scheme)
        .eq_ignore_ascii_case(&normalize_authority(default_authority, scheme))
}

/// An `ObsClient` for the production OBS base with the
/// production scope's environment credentials. The deletion
/// guards read production OBS state, so the base is pinned:
/// `--instance` selects the Gitea account only, never the
/// host, and must not redirect the guard reads to another
/// OBS. The live delete resolves strictly
/// (`discards=false`): a half-configured pair fails fast
/// here, and a run with nothing configured yields no
/// credentials, so the guard reads fail closed themselves
/// when they need them. Both deletion guards use this — the
/// `gitea` group otherwise talks to Gitea alone.
fn obs_client_for_delete<'a>(
    http: &'a dyn HttpClient,
    debug: &Debug,
) -> Result<ObsClient<'a>, GeectlError> {
    let (obs_url, credentials) = crate::cli_arms::resolve_production_obs_for_plan(false)?;
    ObsClient::with_base_and_credentials(http, &obs_url, credentials)
        .map(|client| client.with_debug(debug.clone()))
}

/// An `ObsClient` for the call's OBS base (`--instance` when
/// flagged, else config file / env / default) with the environment
/// OBS credentials for that URL, reporting on the debug channel.
/// Credentials resolve through the shared absent-vs-misconfigured
/// gate (`cli_arms::resolve_obs_for_plan`): a dry run with nothing
/// configured for any scope at all resolves to `None`, and a live
/// call always resolves strictly — a half-configured pair fails
/// fast here, even in dry-run, and with `--instance`, a missing
/// credential for the flagged instance fails fast here too. The
/// operations fail closed themselves when they need credentials.
/// Only `pool-create` uses this — the `gitea` group otherwise
/// talks to Gitea alone (the deletion guards use the
/// production-pinned client above).
fn obs_client<'a>(
    http: &'a dyn HttpClient,
    debug: &Debug,
    live: bool,
    instance: Option<&str>,
) -> Result<ObsClient<'a>, GeectlError> {
    let (obs_url, credentials) = crate::cli_arms::resolve_obs_for_plan(!live, instance)?;
    ObsClient::with_base_and_credentials(http, &obs_url, credentials)
        .map(|client| client.with_debug(debug.clone()))
}

/// Refuse deleting a pool repo whose package is still shipped: still
/// in openSUSE:Factory (not dropped), or in any maintained instance
/// (a maintained product outside Factory). The git-side branch check
/// lives in `repo_delete`; this is the OBS side. The override allows
/// it; a failed read refuses even with the override present, because
/// the override cannot acknowledge what cannot be read. Requires OBS
/// credentials — without them the reads fail closed.
fn refuse_pool_repo_delete_if_shipped(
    obs: &ObsClient,
    package: &str,
    bypass: ShippedHistoryGuardBypass,
) -> Result<(), GeectlError> {
    // Every blocking reason is collected and named in one
    // refusal: a package that is both in Factory and shipped
    // on maintained products names both, not just the first
    // check that failed. A read failure still fails closed
    // immediately, with or without the override.
    let mut blockers: Vec<String> = Vec::new();
    // Dropped from Factory: present means not dropped. A 404 is
    // absence; any other read failure fails closed.
    match obs.package_meta_authenticated("openSUSE:Factory", package) {
        Ok(_) => {
            if !bypass.bypasses() {
                blockers.push(
                    "it is still in openSUSE:Factory; drop it from Factory first".to_string(),
                );
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    // Maintained instances: any instance means shipped on a
    // maintained product outside Factory. Leap 16 has no :Update
    // project, so its products are the git branches (checked in
    // `repo_delete`); this covers the 15.x :Update products.
    let instances = obs.maintained_instances(package, &MaintenanceBranchOptions::new())?;
    if !instances.is_empty() && !bypass.bypasses() {
        let mut products: Vec<String> = instances
            .iter()
            .map(|instance| instance.source_project.clone())
            .collect();
        products.sort();
        products.dedup();
        blockers.push(format!(
            "it is still shipped on {}; retire it from those products first",
            products.join(", ")
        ));
    }
    if !blockers.is_empty() {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            format!(
                "refusing to delete pool/{package}: {}; or pass --i-know-this-destroys-shipped-history to acknowledge the deletion destroys shipped history",
                blockers.join("; ")
            ),
        )
        .with_refusal_blockers(blockers));
    }
    Ok(())
}

/// The OBS packages synced from a Gitea repo: the two-arm
/// discovery `resolve_forward_package` uses — the scmsync-prefix
/// search finds packages whose meta carries `<scmsync>`, and the
/// name search finds Factory packages, whose meta carries none —
/// with each hit verified against its own scmsync, so a prefix
/// collision (`foo` vs `foobar`) or a same-named repo on another
/// host cannot implicate a package that does not sync from this
/// repo. Any branch counts: deleting the repo kills every branch
/// a package tracks, so there is no branch matching here. A hit
/// whose scmsync does not parse is skipped, not an error: it
/// cannot be verified as this repo. A hit whose `_scmsync.obsinfo`
/// is present but unusable is skipped the same way. Any other read
/// error aborts the lookup. Sorted, so the guard's refusal names
/// the same package every run.
fn resolve_scmsync_source_packages(
    obs: &ObsClient,
    repo_url: &str,
    owner: &str,
    repo: &str,
) -> Result<Vec<(String, String)>, GeectlError> {
    let expected_authority = parse_scmsync_url(repo_url)?.authority;
    let mut candidates = obs.search_packages_by_scmsync(repo_url)?;
    for found in obs.search_packages_by_name(repo)? {
        if !candidates
            .iter()
            .any(|hit| hit.project == found.project && hit.name == found.name)
        {
            candidates.push(found);
        }
    }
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
        if !parsed.owner.eq_ignore_ascii_case(owner) || !parsed.repo.eq_ignore_ascii_case(repo) {
            continue;
        }
        if !parsed.authority.eq_ignore_ascii_case(&expected_authority) {
            continue;
        }
        let found = (candidate.project.clone(), candidate.name.clone());
        if !matched.contains(&found) {
            matched.push(found);
        }
    }
    matched.sort();
    Ok(matched)
}

/// Refuse deleting a Gitea repo that is the scmsync source for a
/// package that is a devel source for Factory, in Factory, or
/// shipped in a product: deleting the repo breaks the package's
/// source, and the OBS package cannot be edited directly once it
/// is scmsync-managed, so the package is stuck until the link is
/// moved. The pool case is covered too: a pool repo's package is
/// still in Factory or in a maintained instance, so it refuses
/// with the same semantics as
/// `refuse_pool_repo_delete_if_shipped` (which still runs for pool
/// repos, alongside this). The override allows it; a failed read
/// refuses even with the override present, because the override
/// cannot acknowledge what cannot be read. Requires OBS
/// credentials — without them the reads fail closed.
fn refuse_delete_of_scmsync_source_repo(
    obs: &ObsClient,
    repo_url: &str,
    owner: &str,
    repo: &str,
    bypass: ShippedHistoryGuardBypass,
) -> Result<(), GeectlError> {
    // Every blocking reason is collected and named in one
    // refusal: a package that blocks on several checks, and
    // several packages that block at all, are all named, not
    // just the first check that failed. A read failure still
    // fails closed immediately, with or without the override.
    let mut blockers: Vec<String> = Vec::new();
    // The maintained lookup below is keyed by package name only,
    // so its answer is shared by every same-named candidate:
    // track which names already reported, so the shipment is
    // named once, not once per candidate.
    let mut shipped_reported: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (project, package) in resolve_scmsync_source_packages(obs, repo_url, owner, repo)? {
        // In Factory: present means not dropped — but only the
        // candidate that IS the Factory package counts. The arm
        // is project-aware: a same-named package in another
        // project must not inherit the Factory package's blocker
        // (its own candidate carries that blocker, naming
        // Factory). A 404 is absence; any other read failure
        // fails closed.
        if project == FACTORY_PROJECT {
            match obs.package_meta_authenticated(FACTORY_PROJECT, &package) {
                Ok(_) => {
                    if !bypass.bypasses() {
                        blockers.push(format!(
                            "it is the scmsync source for {project}/{package}, which is still in openSUSE:Factory; drop it from Factory first"
                        ));
                    }
                }
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        // A devel source for Factory: a Factory package records
        // this package as its devel. Only Factory matches count.
        let devel_for: Vec<String> = obs
            .search_packages_by_devel_package(&project, &package)?
            .into_iter()
            .filter(|hit| hit.project == FACTORY_PROJECT)
            .map(|hit| format!("{FACTORY_PROJECT}/{}", hit.name))
            .collect();
        if !devel_for.is_empty() && !bypass.bypasses() {
            blockers.push(format!(
                "it is the scmsync source for {project}/{package}, which is the devel source for {}; move the devel link first with change_devel",
                devel_for.join(", ")
            ));
        }
        // Shipped in a product: any maintained instance means
        // shipped on a maintained product outside Factory. The
        // dry-run is keyed by package name only, so every
        // same-named candidate reports the same shipment — report
        // it once, on the first candidate carrying the name.
        if shipped_reported.insert(package.clone()) {
            let instances = obs.maintained_instances(&package, &MaintenanceBranchOptions::new())?;
            if !instances.is_empty() && !bypass.bypasses() {
                let mut products: Vec<String> = instances
                    .iter()
                    .map(|instance| instance.source_project.clone())
                    .collect();
                products.sort();
                products.dedup();
                blockers.push(format!(
                    "it is the scmsync source for {project}/{package}, which is still shipped on {}; retire it from those products first",
                    products.join(", ")
                ));
            }
        }
    }
    if !blockers.is_empty() {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            format!(
                "refusing to delete {owner}/{repo}: {}; or pass --i-know-this-destroys-shipped-history to acknowledge the deletion destroys shipped history",
                blockers.join("; ")
            ),
        )
        .with_refusal_blockers(blockers));
    }
    Ok(())
}

/// A `GiteaClient` for the configured Gitea instance (config file /
/// env / default) with the Bearer token resolved for that URL — the
/// matching alias's variables when the URL is named in `[instances]`,
/// the plain variables otherwise — reporting on the debug channel.
/// With `--instance`, strictly the flagged alias's variables (see
/// `resolve_gitea_for_instance`); the host stays the configured URL.
/// A dry run with no token configured for any scope plans with none
/// instead of failing on the absent alias. A half-configured or
/// malformed token fails here, in dry-run too.
/// Without a token, a live run fails closed; a dry run builds the
/// planning client instead (see [`GiteaClient::with_base_planning`]):
/// the plan reads public repositories and files nothing, so it
/// needs no credential. `live` says whether this run performs
/// live work: reads pass true — they always need the token —
/// and only a dry-run act passes false. The one construction
/// for the `gitea` group, the `pull-request` group's Gitea
/// backend, and the `meta` group's Gitea arm, so the
/// credential resolution cannot drift between them.
pub(crate) fn gitea_client<'a>(
    http: &'a dyn HttpClient,
    debug: &Debug,
    instance: Option<&str>,
    live: bool,
) -> Result<GiteaClient<'a>, GeectlError> {
    let path = config::config_path()?;
    let file_config = config::load_config_at(&path)?;
    let effective = config::effective_config(&file_config)?;
    // Unreachable by construction — effective_config always yields
    // Some(gitea_url) — but kept as a defensive default rather than
    // an unwrap: a config change must not turn into a panic here.
    let base = effective
        .config
        .gitea_url
        .as_deref()
        .unwrap_or(DEFAULT_GITEA_URL);
    // Both arguments are `base`: it is the effective URL
    // (environment, then config file, then default), so the plain
    // variables belong to it. A second URL must never be resolved
    // here as its own default — resolve it with this `base` as
    // `default_url` instead, or the default's token would be
    // forwarded to that host.
    // With `--instance` the flag selects the account: strictly the
    // alias's own token variables, failing closed on an unknown
    // alias or a missing token — the plain variables never apply
    // here. Without it, the per-URL resolution: the matching
    // alias's variables when one matches, else the plain variables.
    // The alias is validated before the dry-run gate below: an
    // unknown alias must fail as unknown-instance even when
    // nothing is configured — otherwise the gate would match
    // first and plan anonymously against a typoed alias.
    if let Some(alias) = instance {
        let _ = url_for_alias(&file_config.instances, alias)?;
    }
    // A dry run with no token configured for any scope plans with
    // none instead: the planning client is unreachable otherwise,
    // and the strict resolve would fail a plan on a credential
    // it would throw away.
    let credentials = match instance {
        Some(_) if !live && !EnvGiteaAuth::gitea_has_any_token(&file_config.instances)? => {
            Credentials::None
        }
        Some(alias) => EnvGiteaAuth::credentials_for_instance(alias, &file_config.instances)?,
        None => EnvGiteaAuth::credentials_for_url(base, base, &file_config.instances)?,
    };
    // A dry-run plan reads to plan against and files nothing, so
    // it needs no token: with none configured, the planning client
    // reads public repositories unauthenticated. Live, a missing
    // token fails closed with the alias-aware guidance.
    let client = match credentials {
        Credentials::None if !live => GiteaClient::with_base_planning(http, base)?,
        Credentials::None => {
            let credentials =
                require_credentials_for_url(credentials, base, base, &file_config.instances)?;
            GiteaClient::with_base(http, base, credentials)?
        }
        credentials => GiteaClient::with_base(http, base, credentials)?,
    };
    Ok(client.with_debug(debug.clone()))
}

/// The `repo-create` result line: the created repository's full
/// name when live, the requested name in dry-run — plus `(private)`
/// when the `--private` flag is passed and the default branch when
/// given. With `--org` the dry-run line names the org
/// (`org/name`); live, the full name already carries it. The
/// description is long free text and stays JSON-only.
fn repo_create_result_line(
    created: Option<&GiteaRepository>,
    name: &str,
    private: bool,
    default_branch: &Option<String>,
    org: &Option<String>,
) -> String {
    let mut options = Vec::new();
    if private {
        options.push("private".to_string());
    }
    if let Some(branch) = default_branch {
        options.push(format!("default branch {branch}"));
    }
    let suffix = if options.is_empty() {
        String::new()
    } else {
        format!(" ({})", options.join(", "))
    };
    match created {
        Some(repository) => format!("created repository {}{suffix}", repository.full_name),
        None => {
            let target = match org {
                Some(org) => format!("{org}/{name}"),
                None => name.to_string(),
            };
            format!("dry-run: would create repository {target}{suffix}")
        }
    }
}

/// The `repo-fork` result line: the forked repository's full name
/// when live — which carries the new name and the organization —
/// the source coordinates in dry-run (the plan names the fork
/// target).
fn repo_fork_result_line(forked: Option<&GiteaRepository>, owner: &str, repo: &str) -> String {
    match forked {
        Some(repository) => format!(
            "forked repository {owner}/{repo} to {}",
            repository.full_name
        ),
        None => format!("dry-run: would fork repository {owner}/{repo}"),
    }
}

/// Prepend the one-line coordinate header to a text rendering
/// (design rule 1): `header` first, then the body unchanged.
fn with_header(header: &str, text: String) -> String {
    format!("{header}\n{text}")
}

/// Combine a mutation payload and its text lines: `dry_run` joins the
/// payload and goes right after the header line (the branch
/// renderer's order); the plan, when present, joins the payload and
/// follows the header and result lines verbatim.
fn mutation_result(
    mut payload: Value,
    header: String,
    result_line: String,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    payload["dry_run"] = json!(dry_run);
    let mut lines = vec![header, format!("dry_run: {dry_run}"), result_line];
    if let Some(plan) = plan {
        payload["plan"] = json!(plan);
        lines.extend(plan);
    }
    (payload, lines.join("\n"))
}

/// The `repo-list` coordinate header: the filters given, or the
/// token owner's own repos when neither is given.
fn repo_list_header(args: &RepoListArgs) -> String {
    let mut parts = Vec::new();
    match &args.owner {
        Some(owner) => parts.push(format!("owner: {owner}")),
        None if args.org.is_none() => parts.push("owner: own".to_string()),
        None => {}
    }
    if let Some(org) = &args.org {
        parts.push(format!("org: {org}"));
    }
    parts.join(" ")
}

/// The `repo-search` coordinate header: the keyword searched for,
/// quoted, so a newline in the query cannot forge a second header
/// line (stripping alone keeps `\n`).
fn repo_search_header(query: &str) -> String {
    format!("query: {query:?}")
}

fn gitea_repository_json(repository: &GiteaRepository) -> Value {
    json!({
        "owner": { "login": repository.owner.login },
        "name": repository.name,
        "full_name": repository.full_name,
        "parent": repository.parent.as_ref().map(|parent| json!({
            "owner": { "login": parent.owner.login },
            "name": parent.name,
            "full_name": parent.full_name,
        })),
        "default_branch": repository.default_branch,
        "private": repository.private,
        "description": repository.description,
        "website": repository.website,
        "clone_url": repository.clone_url,
        "ssh_url": repository.ssh_url,
        "permissions": repository.permissions.as_ref().map(|permissions| {
            json!({
                "admin": permissions.admin,
                "push": permissions.push,
                "pull": permissions.pull,
            })
        }),
    })
}

fn gitea_branch_json(branch: &GiteaBranch) -> Value {
    json!({
        "name": branch.name,
        "commit": {
            "id": branch.commit.id,
            "message": branch.commit.message,
        },
        "protected": branch.protected,
    })
}

/// A repository as `key: value` lines. The first line already is
/// the coordinate (`repo: owner/name`), so no separate header.
fn render_repository(repository: &GiteaRepository) -> String {
    let mut lines = vec![format!("repo: {}", repository.full_name)];
    if let Some(parent) = &repository.parent {
        lines.push(format!("parent: {}", parent.full_name));
    }
    lines.push(format!("default branch: {}", repository.default_branch));
    lines.push(format!(
        "private: {}",
        if repository.private { "yes" } else { "no" }
    ));
    if let Some(permissions) = &repository.permissions {
        lines.push(format!(
            "push: {}",
            if permissions.push { "yes" } else { "no" }
        ));
    }
    lines.push(format!("clone: {}", repository.clone_url));
    lines.push(format!("ssh: {}", repository.ssh_url));
    lines.join("\n")
}

/// The token owner as `key: value` lines: the login first,
/// then the full name and email only when present.
fn render_whoami(user: &GiteaUser) -> String {
    // Login, full name and email are server-authored free text:
    // strip terminal controls (visibly marked, like the other
    // renders), then flatten newlines — the strip keeps newlines
    // by design, and the render needs one line per field, so a
    // newline in a field must not inject a new line.
    let one_line = |value: &str| strip_terminal_controls_marked(value).replace('\n', " ");
    let mut lines = vec![format!("login: {}", one_line(&user.login))];
    if !user.full_name.is_empty() {
        lines.push(format!("full_name: {}", one_line(&user.full_name)));
    }
    if !user.email.is_empty() {
        lines.push(format!("email: {}", one_line(&user.email)));
    }
    lines.join("\n")
}

fn render_repositories(repositories: &[GiteaRepository]) -> String {
    if repositories.is_empty() {
        return "no repositories".to_string();
    }
    let rows: Vec<Vec<String>> = repositories
        .iter()
        .map(|repository| {
            vec![
                repository.full_name.clone(),
                repository.default_branch.clone(),
                if repository.private {
                    "yes".to_string()
                } else {
                    "no".to_string()
                },
            ]
        })
        .collect();
    render_table(&["NAME", "DEFAULT BRANCH", "PRIVATE"], &rows)
}

fn render_branches(branches: &[GiteaBranch]) -> String {
    if branches.is_empty() {
        return "no branches".to_string();
    }
    let rows: Vec<Vec<String>> = branches
        .iter()
        .map(|branch| {
            vec![
                branch.name.clone(),
                branch.commit.id.clone(),
                if branch.protected {
                    "yes".to_string()
                } else {
                    "no".to_string()
                },
            ]
        })
        .collect();
    render_table(&["NAME", "HEAD", "PROTECTED"], &rows)
}

/// A branch as `key: value` lines. The first line already is the
/// coordinate (`branch: <name>`), so no separate header. The commit
/// message stays when the server sent one.
fn render_branch(branch: &GiteaBranch) -> String {
    let mut lines = vec![format!("branch: {}", branch.name)];
    lines.push(format!("commit: {}", branch.commit.id));
    if !branch.commit.message.is_empty() {
        lines.push(format!("message: {}", branch.commit.message));
    }
    lines.push(format!(
        "protected: {}",
        if branch.protected { "yes" } else { "no" }
    ));
    lines.join("\n")
}

/// A pool resolution as JSON: the package and release asked for,
/// and the pool repo, branch, and head commit they resolve to.
fn pool_resolution_json(package: &str, release: &str, resolved: &PoolResolution) -> Value {
    json!({
        "package": package,
        "release": release,
        "owner": resolved.owner,
        "repo": resolved.repo,
        "branch": resolved.branch,
        "head": resolved.head,
    })
}

/// A pool resolution as `key: value` lines: the repo, branch, and
/// head commit. The package and release are the header, so they
/// are not repeated here.
fn render_pool_resolution(resolved: &PoolResolution) -> String {
    format!(
        "repo: {}/{}\nbranch: {}\nhead: {}",
        resolved.owner, resolved.repo, resolved.branch, resolved.head
    )
}

/// The pool org and template the pool-create leaf uses when the
/// caller names neither: the package's repo lands in `pool`, from
/// the `pool/new_package` template.
const DEFAULT_POOL_ORG: &str = POOL_ORG;
const DEFAULT_POOL_TEMPLATE: &str = "pool/new_package";

/// Create a package from the pool template: generate the pool
/// repository from the template (with its Git Content files),
/// create the OBS package tracking it, and verify the package
/// reports as git-backed. The repo is created in `org` (the pool
/// org by default) from `template` (the pool template by
/// default); the OBS package is created in `project` with the
/// given title and description. The package tracks the new
/// repository's default branch — the template's default branch,
/// read back from the created repository, never assumed. The
/// branch head is read back too: it proves the template's git
/// content landed (an empty repo has no head to read). The OBS
/// sync lands asynchronously: the leaf does not wait for it —
/// the package is git-backed by its meta from creation, and the
/// first sync is observable with `remote package-scmsync`. In
/// dry-run only the plan is recorded — no server is read — and
/// the result carries the planned values with the outcome fields
/// null. When a step after the repo creation fails, the created
/// repo stays behind, and the error names it: delete it and
/// re-run.
fn pool_create(
    gitea: &GiteaClient<'_>,
    obs: &ObsClient<'_>,
    args: &PoolCreateArgs,
    dry_run: &DryRun,
) -> Result<(Value, String), GeectlError> {
    let org = args.org.as_deref().unwrap_or(DEFAULT_POOL_ORG);
    let template = args.template.as_deref().unwrap_or(DEFAULT_POOL_TEMPLATE);
    let (template_owner, template_repo) = parse_gitea_repo(template)?;
    validate_gitea_name(org, "org")?;
    validate_gitea_name(&args.package, "package")?;
    if !valid_obs_name(&args.project) {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            format!("invalid OBS project name: {:?}", args.project),
        ));
    }
    if dry_run.enabled() {
        dry_run.note(&format!(
            "would: create Gitea repository {org}/{} from template {template} (with git content)",
            args.package
        ));
        dry_run.note(&format!(
            "would: create OBS package {}/{} tracking the new repository's default branch",
            args.project, args.package
        ));
        dry_run.note("would: verify the package reports as git-backed");
        return Ok(pool_create_result(
            &args.package,
            &args.project,
            template,
            org,
            None,
            None,
            None,
            None,
            true,
            Some(dry_run.plan()),
        ));
    }
    // The repo pre-check: a repo of this name under the org
    // already existing is a refusal naming it, not a 409 from the
    // generate. Only a NotFound proceeds — any other read failure
    // fails closed.
    match gitea.repo_get(org, &args.package) {
        Ok(_) => {
            return Err(GeectlError::new(
                ErrorKind::InvalidInput,
                format!(
                    "Gitea repository {org}/{} already exists; delete it, or pick another package name",
                    args.package
                ),
            ));
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    // Generate the repo: the create verifies the response (name,
    // owner, privacy) like repo-create does. A failure here may
    // still have created the repo — a lost response, a failed
    // read-back — so probe for it and name it when it exists: the
    // generate error alone never says, and a retry is refused at
    // the pre-check with nothing telling the operator why.
    let created = match gitea.repo_create_from_template(
        &template_owner,
        &template_repo,
        org,
        &args.package,
        &RepoCreateFromTemplateOptions {
            description: Some(args.description.clone()),
            private: false,
        },
        dry_run,
    ) {
        Ok(created) => created.ok_or_else(|| {
            GeectlError::new(
                ErrorKind::InternalError,
                format!("Gitea repository {org}/{} was not created", args.package),
            )
        })?,
        // A 403 from the generate is a permission refusal, not a
        // bad token: the repo pre-check above already succeeded
        // with the same token. Fail closed with how a regular
        // user asks for the pool package to be created, instead
        // of the bare 403 — the generate error path below cannot
        // say that, and the probe there would only re-report the
        // refusal. Only a 403 takes the ask: a 401 keeps the
        // kind's generic remediation — the status rides on the
        // error, so the guard matches on it. A read-back failure
        // is excluded on its typed flag: it already proves the repo was created, so
        // it falls through to pool_create_generate_error, which
        // returns it as-is naming the leftover — the guidance
        // here would hide the created repo.
        Err(err)
            if err.kind() == ErrorKind::AuthFailed
                && err.status() == Some(403)
                && !err.creation_proven() =>
        {
            let what = if org.eq_ignore_ascii_case(DEFAULT_POOL_ORG) {
                "pool package"
            } else {
                "repository"
            };
            return Err(write_permission_denied(
                &format!(
                    "cannot create repository {org}/{} from template {template_owner}/{template_repo}: the token owner lacks permission to create repositories in the {org} organization",
                    args.package
                ),
                org,
                what,
                "repository",
                403,
            ));
        }
        Err(err) => return Err(pool_create_generate_error(gitea, org, &args.package, err)),
    };
    // Everything after the repo creation is one fallible unit: a
    // failure names every leftover, so the operator knows what to
    // delete (and re-run) — the repo always, and the OBS package
    // too when the failure came at or after its creation. Naming
    // only the repo loops forever then: the re-run refuses at the
    // package's own existence check.
    let (branch, head, scmsync_url) = pool_create_wire_and_verify(
        gitea,
        obs,
        &created,
        &args.project,
        &args.package,
        &args.title,
        &args.description,
        dry_run,
    )
    .map_err(|failure| {
        pool_create_wire_error(obs, &args.project, &args.package, &created, failure)
    })?;
    Ok(pool_create_result(
        &args.package,
        &args.project,
        template,
        org,
        Some(&created),
        Some(&branch),
        Some(&head),
        Some(&scmsync_url),
        false,
        None,
    ))
}

/// A `pool_create` generate failure with the leftover named when
/// the repo was created after all: a lost response or a failed
/// read-back leaves the repo behind, and the generate error alone
/// never says so. A 409 names the target repo and the remedy — the
/// 409 itself names only the template's generate endpoint, and
/// only a concurrent create between the pre-check and the generate
/// reaches it. Any other error probes the repo: found, the error
/// names it; missing (a bad template created nothing), the
/// original error stands; a failed probe names the repo that may
/// have been created rather than masking the original error. A
/// read-back failure is returned as-is: it already proves the repo
/// was created and already carries the remedy, so wrapping it
/// would double the remedy — or, on a failed probe, hedge a proven
/// creation.
fn pool_create_generate_error(
    gitea: &GiteaClient<'_>,
    org: &str,
    package: &str,
    err: GeectlError,
) -> GeectlError {
    if err.kind() == ErrorKind::AlreadyExists {
        return GeectlError::new(
            err.kind(),
            format!(
                "Gitea repository {org}/{package} already exists: {err}; delete the repository and re-run"
            ),
        )
        .with_status_opt(err.status());
    }
    // A read-back failure already proves the repo was created and
    // already carries the remedy — return it as-is, never wrap it
    // again or downgrade it to "may have been created". The probe
    // below cannot prove more than the read-back already did, and
    // wrapping would double the remedy in the Ok arm and hedge the
    // proven creation in the Err arm. The read-back carries that
    // as a typed flag from the generate call, not a matched
    // substring, so a wording change cannot silently lose it.
    if err.creation_proven() {
        return err;
    }
    match gitea.repo_get(org, package) {
        Ok(existing) => GeectlError::new(
            err.kind(),
            format!(
                "creation failed after creating Gitea repository {}: {err}; delete the repository and re-run",
                existing.full_name
            ),
        )
        .with_status_opt(err.status()),
        // A probe that finds no repo proves nothing was created,
        // so the original error stands; any other probe failure
        // leaves the outcome unknown, and the repo may exist.
        Err(probe_err) if probe_err.kind() == ErrorKind::NotFound => err,
        Err(_) => GeectlError::new(
            err.kind(),
            format!(
                "creation failed for Gitea repository {org}/{package} and the repository could not be probed: {err}; the repository may have been created — delete it if it exists and re-run"
            ),
        )
        .with_status_opt(err.status()),
    }
}

/// A `pool_create` wire-and-verify failure: the error plus whether
/// the OBS package is known created, or may have been created. The
/// flags are set at the wrap sites — `package_created` where a
/// successful meta read proves the package exists (the create
/// returned ok before the verification read, or the read returned
/// a meta that mismatches), `package_maybe_created` where the
/// create itself failed ambiguously — never inferred from the
/// error text downstream, so a wording change cannot silently
/// drop the package from the message.
struct PoolCreateWireFailure {
    err: GeectlError,
    package_created: bool,
    package_maybe_created: bool,
}

impl PoolCreateWireFailure {
    fn new(err: GeectlError) -> Self {
        Self {
            err,
            package_created: false,
            package_maybe_created: false,
        }
    }

    fn package_created(err: GeectlError) -> Self {
        Self {
            err,
            package_created: true,
            package_maybe_created: false,
        }
    }

    fn maybe_created(err: GeectlError) -> Self {
        Self {
            err,
            package_created: false,
            package_maybe_created: true,
        }
    }
}

impl From<GeectlError> for PoolCreateWireFailure {
    fn from(err: GeectlError) -> Self {
        Self::new(err)
    }
}

/// A `pool_create` wire-and-verify failure with every leftover
/// named: the repo exists past generate, and the OBS package
/// exists too when the failure came at or after its creation —
/// probe for it. Naming only the repo loops forever then, because
/// the re-run refuses at the package's own existence check. A
/// failed probe keeps the repo-only message rather than masking
/// the original error — unless the failure itself already proves
/// the package was created (the `package_created` flag set at the
/// verification-read wrap site: the create returned ok before the
/// read), in which case the package is named with no probe read
/// spent on it; and when the create itself failed ambiguously (the
/// `package_maybe_created` flag) and the probe cannot settle it
/// either, the package is named as one that may exist.
fn pool_create_wire_error(
    obs: &ObsClient<'_>,
    project: &str,
    package: &str,
    created: &GiteaRepository,
    failure: PoolCreateWireFailure,
) -> GeectlError {
    let PoolCreateWireFailure {
        err,
        package_created,
        package_maybe_created,
    } = failure;
    // A proven-created package is named with no probe read spent
    // on it; otherwise the probe decides. A probe that finds no
    // package proves nothing was created, so the repo-only message
    // stands; any other probe failure leaves the outcome unknown,
    // and a package the ambiguous create may have left behind is
    // named as one that may exist rather than dropped.
    if package_created {
        return GeectlError::new(
            err.kind(),
            format!(
                "creation failed after creating Gitea repository {} and OBS package {project}/{package}: {err}; delete the repository and the package and re-run",
                created.full_name
            ),
        )
        .with_status_opt(err.status());
    }
    match obs.package_meta_authenticated(project, package) {
        Ok(_) => GeectlError::new(
            err.kind(),
            format!(
                "creation failed after creating Gitea repository {}: OBS package {project}/{package} exists: {err}; delete the repository and the package and re-run",
                created.full_name
            ),
        )
        .with_status_opt(err.status()),
        Err(probe_err) if probe_err.kind() == ErrorKind::NotFound => GeectlError::new(
            err.kind(),
            format!(
                "creation failed after creating Gitea repository {}: {err}; delete the repository and re-run",
                created.full_name
            ),
        )
        .with_status_opt(err.status()),
        Err(_) if package_maybe_created => GeectlError::new(
            err.kind(),
            format!(
                "creation failed after creating Gitea repository {}: {err}; the OBS package {project}/{package} may have been created — delete the repository and the package if it exists and re-run",
                created.full_name
            ),
        )
        .with_status_opt(err.status()),
        Err(_) => GeectlError::new(
            err.kind(),
            format!(
                "creation failed after creating Gitea repository {}: {err}; delete the repository and re-run",
                created.full_name
            ),
        )
        .with_status_opt(err.status()),
    }
}

/// How many times the branch-list read is tried while it comes
/// back empty, and how long to wait between reads: a
/// just-generated repo lists no branches for a variable window
/// after generate.
const POOL_CREATE_BRANCH_LIST_ATTEMPTS: usize = 5;
const POOL_CREATE_BRANCH_LIST_POLL: std::time::Duration = std::time::Duration::from_millis(500);

/// Read the branch list of a just-generated repo, re-reading
/// while it comes back empty: the list lags the generate for a
/// variable window, and the first empty read must not fail a repo
/// that would have listed its branch a moment later. A read error
/// fails at once — only an empty list is retried — and a list
/// that stays empty after the attempts is returned as-is for the
/// caller to report.
fn read_branch_list_until_non_empty(
    gitea: &GiteaClient<'_>,
    owner: &str,
    repo: &str,
) -> Result<Vec<GiteaBranch>, GeectlError> {
    let mut attempts = 0;
    loop {
        let branches = gitea.branch_list(owner, repo)?;
        if !branches.is_empty() || attempts >= POOL_CREATE_BRANCH_LIST_ATTEMPTS - 1 {
            return Ok(branches);
        }
        attempts += 1;
        std::thread::sleep(POOL_CREATE_BRANCH_LIST_POLL);
    }
}

/// Generate-side follow-through for `pool_create`: read the new
/// repo's default branch and head (the git content landed), build
/// the scmsync URL from the server's clone URL, create the OBS
/// package tracking it, and verify the package's meta carries
/// that URL. Returns the branch, head, and scmsync URL.
#[allow(clippy::too_many_arguments)]
fn pool_create_wire_and_verify(
    gitea: &GiteaClient<'_>,
    obs: &ObsClient<'_>,
    created: &GiteaRepository,
    project: &str,
    package: &str,
    title: &str,
    description: &str,
    dry_run: &DryRun,
) -> Result<(String, String, String), PoolCreateWireFailure> {
    let branch = created.default_branch.clone();
    // A repo with no default branch has no branch to read a head
    // from. The template most likely carries no commits — but the
    // server may simply not have reported a default branch yet, so
    // the message says only what is known. Say so directly — the
    // branch-list error below would otherwise report
    // "no branch  on …" with an empty name.
    if branch.is_empty() {
        return Err(PoolCreateWireFailure::new(GeectlError::new(
            ErrorKind::NotFound,
            format!(
                "the generated repository {} has no default branch; the template appears to carry no commits",
                created.full_name
            ),
        )));
    }
    // The clone URL is server data: pin it to this client's
    // Gitea host and reject `?`/`#` — a `#` would truncate the
    // scmsync URL built from it, and a `?` query could carry a
    // trackingbranch that overrides the branch. The parse also
    // refuses a non-http(s) scheme, so no `ext::` transport
    // reaches the scmsync URL.
    let clone_url = &created.clone_url;
    if clone_url.contains('?') || clone_url.contains('#') {
        return Err(PoolCreateWireFailure::new(GeectlError::new(
            ErrorKind::ServerError,
            format!("unexpected Gitea clone URL for the created repository: {clone_url:?}"),
        )));
    }
    let parsed = parse_scmsync_url(clone_url)?;
    let scheme = if gitea.base_url().starts_with("https://") {
        "https"
    } else {
        "http"
    };
    if !parsed
        .authority
        .eq_ignore_ascii_case(&normalize_authority(gitea.authority(), scheme))
    {
        return Err(PoolCreateWireFailure::new(GeectlError::new(
            ErrorKind::ConfigError,
            format!(
                "the Gitea clone URL {clone_url:?} is on another host; this client is configured for {}",
                gitea.base_url()
            ),
        )));
    }
    // The branch head proves the template's git content landed:
    // an empty repo has no head to read. Read it from the branch
    // list, not the single-branch endpoint: on a just-generated
    // repo the single-branch read 404s for a variable window
    // after generate even though the branch already exists and
    // the list already returns it. The list lags too — it comes
    // back empty for a variable window after generate — so an
    // empty list is re-read a few times before it fails.
    let branches = read_branch_list_until_non_empty(gitea, &created.owner.login, &created.name)?;
    let head = match branches.iter().find(|b| b.name == branch) {
        Some(found) => found.commit.id.clone(),
        None => {
            let message = if branches.is_empty() {
                format!(
                    "no branch {branch} on {}: the branch list came back empty",
                    created.full_name
                )
            } else {
                format!(
                    "no branch {branch} on {}: available branches: {}",
                    created.full_name,
                    branches
                        .iter()
                        .map(|b| b.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            return Err(PoolCreateWireFailure::new(GeectlError::new(
                ErrorKind::NotFound,
                message,
            )));
        }
    };
    // The established scmsync form (branch, maintenance-branch)
    // names the repo without the clone URL's `.git` suffix.
    let scmsync_url = format!(
        "{}#{branch}",
        clone_url.strip_suffix(".git").unwrap_or(clone_url)
    );
    parse_scmsync_url(&scmsync_url)?;
    // Create the OBS package tracking the new repo. An existing
    // package is refused (no force: a re-run after a partial
    // failure is refused at the repo pre-check first).
    let options = CreatePackageOptions {
        scmsync: Some(scmsync_url.clone()),
        force: false,
    };
    // The create signals whether the PUT may have applied: only
    // a lost PUT response is ambiguous, and the caller names the
    // package that may exist when its probe cannot settle it
    // either. A failure before the create request (invalid names,
    // invalid scmsync, missing credentials, a git-managed project,
    // an already-existing package, a failed project-meta read)
    // carries no such signal, so the caller no longer names a
    // package this run never created.
    obs.create_package_with_options(project, package, title, description, &options, dry_run)
        .map_err(|err| {
            if err.may_have_applied() {
                PoolCreateWireFailure::maybe_created(err)
            } else {
                PoolCreateWireFailure::new(err)
            }
        })?;
    // Verify the package's meta carries the scmsync URL that was
    // written: a package whose meta names another repo is a
    // server error, not a git-backed package. The package exists
    // from here on — the create above returned ok — so a failed
    // verification read still leaves that package behind, and the
    // error says so: a probe from the caller cannot prove it when
    // the same read keeps failing.
    let meta = obs.package_meta_authenticated(project, package).map_err(|err| {
        PoolCreateWireFailure::package_created(
            GeectlError::new(
                err.kind(),
                format!("package {project}/{package} was created but its verification read failed: {err}"),
            )
            .with_status_opt(err.status()),
        )
    })?;
    // The meta read succeeded, so the package provably exists:
    // both mismatch arms carry that, so a failed probe downstream
    // still names it.
    match meta.scmsync.as_deref() {
        Some(url) if url == scmsync_url => {}
        Some(url) => {
            return Err(PoolCreateWireFailure::package_created(GeectlError::new(
                ErrorKind::ServerError,
                format!(
                    "package {project}/{package} carries scmsync {url:?}, not the created repository {scmsync_url:?}"
                ),
            )));
        }
        None => {
            return Err(PoolCreateWireFailure::package_created(GeectlError::new(
                ErrorKind::ServerError,
                format!(
                    "package {project}/{package} carries no scmsync after creation; expected {scmsync_url:?}"
                ),
            )));
        }
    }
    Ok((branch, head, scmsync_url))
}

/// The `pool-create` result: the package, project, template, and
/// org asked for; the created repository, branch, head, and
/// scmsync URL when live; null outcome fields in dry-run.
#[allow(clippy::too_many_arguments)]
fn pool_create_result(
    package: &str,
    project: &str,
    template: &str,
    org: &str,
    repository: Option<&GiteaRepository>,
    branch: Option<&str>,
    head: Option<&str>,
    scmsync_url: Option<&str>,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let payload = json!({
        "package": package,
        "project": project,
        "template": template,
        "org": org,
        "git_backed": !dry_run,
        "repository": repository.map(gitea_repository_json),
        "branch": branch,
        "head": head,
        "scmsync_url": scmsync_url,
    });
    let result_line = if dry_run {
        format!(
            "dry-run: would create package {package} in project {project} from template {template}: repository {org}/{package}, tracking the new repository's default branch"
        )
    } else {
        let branch = branch.unwrap_or("?");
        let head = head.unwrap_or("?");
        let scmsync_url = scmsync_url.unwrap_or("?");
        format!(
            "created package {package} in project {project} from template {template}: repository {org}/{package} (branch {branch}, head {head:.12}), tracking {scmsync_url}"
        )
    };
    mutation_result(
        payload,
        format!("package: {package} project: {project}"),
        result_line,
        dry_run,
        plan,
    )
}

/// One tree entry as JSON: the path, mode, kind, size, and SHA.
fn gitea_tree_entry_json(entry: &GiteaTreeEntry) -> Value {
    json!({
        "path": entry.path,
        "mode": entry.mode,
        "type": entry.entry_type,
        "size": entry.size,
        "sha": entry.sha,
    })
}

/// A tree as text: the tree SHA first — the stable identity of
/// the contents — then the entries as a table. A truncated
/// listing says so: the entries are partial then, the SHA exact.
/// An empty tree reads `no entries`. Paths, modes, types, and
/// entry SHAs are server free text: terminal controls are stripped
/// at the render, leaving a marker where characters were removed,
/// and newlines are flattened — the table needs one line per entry.
fn render_tree(tree: &GiteaTree) -> String {
    let mut text = format!("tree: {}", tree.sha);
    if tree.truncated {
        text.push_str("\ntruncated: yes");
    }
    if tree.entries.is_empty() {
        text.push_str("\nno entries");
        return text;
    }
    let rows: Vec<Vec<String>> = tree
        .entries
        .iter()
        .map(|entry| {
            vec![
                strip_terminal_controls_marked(&entry.path).replace('\n', " "),
                strip_terminal_controls_marked(&entry.mode).replace('\n', " "),
                strip_terminal_controls_marked(&entry.entry_type).replace('\n', " "),
                entry
                    .size
                    .map(|size| size.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                strip_terminal_controls_marked(&entry.sha).replace('\n', " "),
            ]
        })
        .collect();
    text.push_str(&format!(
        "\n{}",
        render_table(&["PATH", "MODE", "TYPE", "SIZE", "SHA"], &rows)
    ));
    text
}

/// One commit status as JSON: the id, state, target URL,
/// description, context, reporting user, and timestamps.
fn commit_status_json(status: &GiteaCommitStatus) -> Value {
    json!({
        "id": status.id,
        "state": status.state,
        "target_url": status.target_url,
        "description": status.description,
        "context": status.context,
        "creator": status.creator.as_ref().map(|creator| creator.login.clone()),
        "created_at": status.created_at,
        "updated_at": status.updated_at,
    })
}

/// Commit statuses as a table: context, state, description, and
/// target URL. An empty list reads `no statuses`. The context,
/// description, and target URL are stripped at the render, leaving
/// a marker where characters were removed: they are server free
/// text and reach the terminal through this table.
fn render_commit_statuses(statuses: &[GiteaCommitStatus]) -> String {
    if statuses.is_empty() {
        return "no statuses".to_string();
    }
    let rows: Vec<Vec<String>> = statuses
        .iter()
        .map(|status| {
            // Description and context are server-authored free text:
            // strip terminal controls, then flatten newlines — the
            // strip keeps newlines by design, and the table needs
            // one line per status.
            vec![
                strip_terminal_controls_marked(&status.context).replace('\n', " "),
                status.state.clone(),
                strip_terminal_controls_marked(&status.description).replace('\n', " "),
                strip_terminal_controls_marked(&status.target_url),
            ]
        })
        .collect();
    render_table(&["CONTEXT", "STATE", "DESCRIPTION", "TARGET"], &rows)
}

/// The maintainership read as its JSON payload and its text
/// rendering: the whole document in both — the typed form is the
/// document, so the payload carries the project scope and every
/// package scope, and the text lists them one per line.
fn maintainers_result(owner: &str, repo: &str, maintainership: &Maintainership) -> (Value, String) {
    (
        maintainership_json(owner, repo, maintainership),
        with_header(
            &format!("owner: {owner} repo: {repo}"),
            render_maintainership(maintainership),
        ),
    )
}

/// The `team-list` result as JSON: the org and one entry per
/// team. A team carries its id, name, description, organization,
/// and permission — the per-unit grants are repo-access detail,
/// not the membership identity, and are not carried.
fn team_list_result(org: &str, teams: &[GiteaTeam]) -> (Value, String) {
    (
        json!({
            "org": org,
            "teams": teams.iter().map(gitea_team_json).collect::<Vec<_>>(),
        }),
        with_header(&format!("org: {org}"), render_teams(teams)),
    )
}

/// A team as JSON: the id, name, description, organization, and
/// permission.
fn gitea_team_json(team: &GiteaTeam) -> Value {
    json!({
        "id": team.id,
        "name": team.name,
        "description": team.description,
        "organization": team.organization.as_ref().map(|org| org.name.clone()),
        "permission": team.permission.as_str(),
    })
}

/// The teams as a table: id, name, and permission. An org with
/// no teams reads `no teams`. The name is server-authored free
/// text and an unknown permission reads back verbatim, so both
/// are stripped at the render, leaving a marker where characters
/// were removed, then newlines are flattened — the table needs
/// one line per team.
fn render_teams(teams: &[GiteaTeam]) -> String {
    if teams.is_empty() {
        return "no teams".to_string();
    }
    let one_line = |value: &str| strip_terminal_controls_marked(value).replace('\n', " ");
    let rows: Vec<Vec<String>> = teams
        .iter()
        .map(|team| {
            vec![
                team.id.to_string(),
                one_line(&team.name),
                one_line(team.permission.as_str()),
            ]
        })
        .collect();
    render_table(&["ID", "NAME", "PERMISSION"], &rows)
}

/// The `team-list-members` result as JSON: the team id and the
/// member logins, in server order.
fn team_members_result(id: i64, members: &[GiteaOwner]) -> (Value, String) {
    (
        json!({
            "team_id": id,
            "members": members.iter().map(|member| member.login.clone()).collect::<Vec<_>>(),
        }),
        with_header(&format!("team: {id}"), render_team_members(members)),
    )
}

/// The member logins, one per line. A team with no members reads
/// `no members`. Logins are server strings: strip terminal
/// controls (visibly marked) and flatten newlines, so a login
/// cannot inject a line or an escape sequence.
fn render_team_members(members: &[GiteaOwner]) -> String {
    if members.is_empty() {
        return "no members".to_string();
    }
    members
        .iter()
        .map(|member| strip_terminal_controls_marked(&member.login).replace('\n', " "))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The `team-member-get` result as JSON: the team id and the
/// member login. The read succeeding is the membership proof, so
/// the text states the membership outright. The login is a server
/// string, so it is stripped at the render like the other team
/// renders, with newlines flattened to one line.
fn team_member_result(id: i64, member: &GiteaOwner) -> (Value, String) {
    (
        json!({
            "team_id": id,
            "login": member.login,
        }),
        format!(
            "team: {id} member: {}",
            strip_terminal_controls_marked(&member.login).replace('\n', " ")
        ),
    )
}

fn maintainership_json(owner: &str, repo: &str, maintainership: &Maintainership) -> Value {
    let mut packages = serde_json::Map::new();
    for (name, info) in &maintainership.packages {
        packages.insert(name.clone(), maintainer_info_json(info));
    }
    json!({
        "owner": owner,
        "repo": repo,
        "version": maintainership.version,
        "project": maintainer_info_json(&maintainership.project),
        "packages": packages,
    })
}

fn maintainer_info_json(info: &MaintainerInfo) -> Value {
    json!({
        "users": info.users,
        "groups": info.groups,
    })
}

/// The maintainership as `key: value` lines: the project scope
/// first, then one line per package (sorted). An empty scope reads
/// `-`; a document with no maintainers at all reads `no
/// maintainers`.
fn render_maintainership(maintainership: &Maintainership) -> String {
    if maintainership.project.names().is_empty() && maintainership.packages.is_empty() {
        return "no maintainers".to_string();
    }
    let mut lines = vec![format!(
        "project: {}",
        maintainer_names_or_dash(&maintainership.project)
    )];
    for (package, info) in &maintainership.packages {
        lines.push(format!("{package}: {}", maintainer_names_or_dash(info)));
    }
    lines.join("\n")
}

/// One scope's maintainers as a comma-separated list (`@`-prefixed
/// groups), or `-` when the scope has none.
fn maintainer_names_or_dash(info: &MaintainerInfo) -> String {
    let names = info.names();
    if names.is_empty() {
        "-".to_string()
    } else {
        names.join(", ")
    }
}

/// Render rows as a space-aligned table with a header row. Widths are
/// the widest value in the printed set, in characters.
fn render_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = headers
        .iter()
        .map(|header| header.chars().count())
        .collect();
    for row in rows {
        // A row longer than the headers would panic on the width
        // lookup below; fail with a clear message instead of an
        // index-out-of-bounds panic in the shipped binary.
        assert_eq!(
            row.len(),
            headers.len(),
            "row has {} cells, headers have {}",
            row.len(),
            headers.len()
        );
        for (index, cell) in row.iter().enumerate() {
            widths[index] = widths[index].max(cell.chars().count());
        }
    }
    let mut lines = vec![join_row(headers, &widths)];
    for row in rows {
        let cells: Vec<&str> = row.iter().map(String::as_str).collect();
        lines.push(join_row(&cells, &widths));
    }
    lines.join("\n")
}

fn join_row(cells: &[&str], widths: &[usize]) -> String {
    cells
        .iter()
        .enumerate()
        .map(|(index, cell)| format!("{:<width$}", cell, width = widths[index]))
        .collect::<Vec<_>>()
        .join(" ")
        .trim_end()
        .to_string()
}

/// The payload for a build-link comment: the reference, the
/// test project and package, the link, the created comment
/// (`null` in dry-run), and `dry_run`, plus the plan in dry-run.
fn build_comment_payload(
    reference: &PullRequestRef,
    project: &str,
    package: &str,
    link: &str,
    comment: &Option<ReviewComment>,
    dry_run: &DryRun,
) -> Result<Value, GeectlError> {
    let mut payload = json!({
        "reference": reference.to_string(),
        "project": project,
        "package": package,
        "link": link,
        "comment": match comment {
            Some(comment) => payload_json(comment)?,
            None => Value::Null,
        },
        "dry_run": dry_run.enabled(),
    });
    add_plan(&mut payload, dry_run);
    Ok(payload)
}

/// The text for a build-link comment: the header first — the
/// reference and the test project/package — then the posted
/// comment body in full, so a dry-run shows the comment that
/// would be posted.
fn build_comment_text(
    reference: &PullRequestRef,
    project: &str,
    package: &str,
    comment: &Option<ReviewComment>,
    body: &str,
    dry_run: &DryRun,
) -> String {
    if dry_run.enabled() {
        format!(
            "dry-run: would post the build-link comment on {reference} for {project}/{package}:\n{body}"
        )
    } else {
        match comment {
            Some(comment) => format!(
                "posted the build-link comment on {reference} (comment {} by {}) for {project}/{package}:\n{body}",
                comment.id, comment.author
            ),
            None => format!(
                "posted the build-link comment on {reference} for {project}/{package}:\n{body}"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, Command};
    use crate::gitea::{
        GiteaAccessMode, GiteaBranchCommit, GiteaOwner, GiteaParent, GiteaPermissions,
        GiteaTeamOrg, GiteaTree, GiteaTreeEntry,
    };
    use crate::obs::maintenance::NO_MAINTAINED_INSTANCES_DIAGNOSIS;
    use crate::obs::test_support::{basic_credentials, FakeHttp};
    use crate::url::build_url;
    use clap::Parser;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn parse(args: &[&str]) -> GiteaCommand {
        match Cli::parse_from(args).command {
            Some(Command::Gitea { command }) => command,
            _ => panic!("expected a gitea command, got {:?}", args),
        }
    }

    #[test]
    fn gitea_maintainers_command_parses() {
        assert!(matches!(
            parse(&["geectl", "gitea", "maintainers", "pool", "systemd"]),
            GiteaCommand::Maintainers { .. }
        ));
    }

    #[test]
    fn pool_resolve_command_parses() {
        match parse(&["geectl", "gitea", "pool-resolve", "systemd", "leap-16.0"]) {
            GiteaCommand::PoolResolve { package, release } => {
                assert_eq!(package, "systemd");
                assert_eq!(release, "leap-16.0");
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn pool_create_command_parses() {
        match parse(&[
            "geectl",
            "gitea",
            "pool-create",
            "new-package",
            "--project",
            "home:alice",
            "--title",
            "New package",
            "--description",
            "A new package",
        ]) {
            GiteaCommand::PoolCreate(args) => {
                assert_eq!(args.package, "new-package");
                assert_eq!(args.project, "home:alice");
                assert_eq!(args.title, "New package");
                assert_eq!(args.description, "A new package");
                assert_eq!(args.org, None);
                assert_eq!(args.template, None);
            }
            _ => panic!("wrong variant"),
        }
    }

    fn pool_args() -> PoolCreateArgs {
        PoolCreateArgs {
            package: "new-package".to_string(),
            project: "home:alice".to_string(),
            title: "New package".to_string(),
            description: "A new package".to_string(),
            org: None,
            template: None,
        }
    }

    fn pool_clients<'a>(http: &'a FakeHttp) -> (ObsClient<'a>, GiteaClient<'a>) {
        let obs = ObsClient::with_credentials(http, basic_credentials()).unwrap();
        let gitea = GiteaClient::with_base(
            http,
            "https://example.com",
            Credentials::Bearer {
                token: "test-token".to_string(),
            },
        )
        .unwrap();
        (obs, gitea)
    }

    /// The generate response for the created repo: the clone URL
    /// the scmsync URL is built from, and the template's default
    /// branch `main`.
    fn pool_created_repo_body() -> String {
        r#"{"id": 7, "owner": {"login": "pool"}, "name": "new-package", "full_name": "pool/new-package", "description": "A new package", "empty": false, "private": false, "fork": false, "parent": null, "html_url": "https://example.com/pool/new-package", "ssh_url": "gitea@example.com:pool/new-package.git", "clone_url": "https://example.com/pool/new-package.git", "default_branch": "main", "created_at": "2026-11-21T00:00:00Z"}"#.to_string()
    }

    fn pool_branch_body() -> String {
        r#"{"name": "main", "commit": {"id": "0123456789abcdef0123456789abcdef01234567", "message": "template files"}, "protected": false}"#.to_string()
    }

    fn pool_project_meta() -> String {
        r#"<project name="home:alice"><title>home</title><description>home</description></project>"#
            .to_string()
    }

    fn pool_package_meta(scmsync: &str) -> String {
        format!(
            r#"<package name="new-package" project="home:alice"><title>New package</title><description>A new package</description><scmsync>{scmsync}</scmsync></package>"#
        )
    }

    #[test]
    fn pool_create_dry_run_records_the_plan_and_reads_nothing() {
        let http = FakeHttp::new();
        let (obs, gitea) = pool_clients(&http);
        let dry_run = DryRun::new(true);
        let (payload, text) = pool_create(&gitea, &obs, &pool_args(), &dry_run).unwrap();
        assert_eq!(payload["package"], "new-package");
        assert_eq!(payload["project"], "home:alice");
        assert_eq!(payload["template"], "pool/new_package");
        assert_eq!(payload["org"], "pool");
        assert_eq!(payload["git_backed"], false);
        assert_eq!(payload["repository"], Value::Null);
        assert_eq!(payload["branch"], Value::Null);
        assert_eq!(payload["head"], Value::Null);
        assert_eq!(payload["scmsync_url"], Value::Null);
        assert_eq!(payload["dry_run"], true);
        let plan = payload["plan"].as_array().unwrap();
        assert_eq!(plan.len(), 3);
        assert_eq!(
            plan[0].as_str().unwrap(),
            "[dry-run] would: create Gitea repository pool/new-package from template pool/new_package (with git content)"
        );
        assert_eq!(
            plan[1].as_str().unwrap(),
            "[dry-run] would: create OBS package home:alice/new-package tracking the new repository's default branch"
        );
        assert_eq!(
            plan[2].as_str().unwrap(),
            "[dry-run] would: verify the package reports as git-backed"
        );
        assert!(text.contains(
            "dry-run: would create package new-package in project home:alice from template pool/new_package"
        ));
        assert!(http.get_calls().is_empty());
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn pool_create_live_creates_repo_and_package_and_verifies() {
        let scmsync = "https://example.com/pool/new-package#main";
        let http = FakeHttp::new()
            .with_get_error(
                "https://example.com/api/v1/repos/pool/new-package",
                ErrorKind::NotFound,
            )
            .with_post(
                "https://example.com/api/v1/repos/pool/new_package/generate",
                &pool_created_repo_body(),
            )
            .with_get(
                "https://example.com/api/v1/repos/pool/new-package/branches?page=1&limit=50",
                &format!("[{}]", pool_branch_body()),
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/_meta",
                &pool_project_meta(),
            )
            .with_get_error_sequence(
                "https://api.opensuse.org/source/home:alice/new-package/_meta",
                &[ErrorKind::NotFound],
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/new-package/_meta",
                &pool_package_meta(scmsync),
            )
            .with_put(
                "https://api.opensuse.org/source/home:alice/new-package/_meta",
                r#"<status code="ok"/>"#,
            );
        let (obs, gitea) = pool_clients(&http);
        let (payload, text) = pool_create(&gitea, &obs, &pool_args(), &DryRun::new(false)).unwrap();
        assert_eq!(payload["package"], "new-package");
        assert_eq!(payload["project"], "home:alice");
        assert_eq!(payload["git_backed"], true);
        assert_eq!(payload["repository"]["full_name"], "pool/new-package");
        assert_eq!(payload["branch"], "main");
        assert_eq!(payload["head"], "0123456789abcdef0123456789abcdef01234567");
        assert_eq!(payload["scmsync_url"], scmsync);
        assert_eq!(payload["dry_run"], false);
        assert!(text.contains(
            "created package new-package in project home:alice from template pool/new_package: repository pool/new-package (branch main, head 0123456789ab), tracking https://example.com/pool/new-package#main"
        ));
        // The package PUT carries the scmsync URL the generate
        // produced: the repo's clone URL with the default branch,
        // without the `.git` suffix.
        let puts = http.put_calls();
        assert_eq!(puts.len(), 1);
        assert_eq!(
            puts[0].0,
            "https://api.opensuse.org/source/home:alice/new-package/_meta"
        );
        assert!(puts[0].1.contains(&format!("<scmsync>{scmsync}</scmsync>")));
    }

    #[test]
    fn pool_create_reads_the_head_from_the_branch_list() {
        // A just-generated repo 404s the single-branch read for a
        // variable window after generate while the branch list
        // already returns the branch: pool_create reads the head
        // from the list, so a 404 on the single-branch endpoint
        // is not a failure.
        let scmsync = "https://example.com/pool/new-package#main";
        let http = FakeHttp::new()
            .with_get_error(
                "https://example.com/api/v1/repos/pool/new-package",
                ErrorKind::NotFound,
            )
            .with_post(
                "https://example.com/api/v1/repos/pool/new_package/generate",
                &pool_created_repo_body(),
            )
            .with_get_error(
                "https://example.com/api/v1/repos/pool/new-package/branches/main",
                ErrorKind::NotFound,
            )
            .with_get(
                "https://example.com/api/v1/repos/pool/new-package/branches?page=1&limit=50",
                &format!("[{}]", pool_branch_body()),
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/_meta",
                &pool_project_meta(),
            )
            .with_get_error_sequence(
                "https://api.opensuse.org/source/home:alice/new-package/_meta",
                &[ErrorKind::NotFound],
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/new-package/_meta",
                &pool_package_meta(scmsync),
            )
            .with_put(
                "https://api.opensuse.org/source/home:alice/new-package/_meta",
                r#"<status code="ok"/>"#,
            );
        let (obs, gitea) = pool_clients(&http);
        let (payload, _) = pool_create(&gitea, &obs, &pool_args(), &DryRun::new(false)).unwrap();
        assert_eq!(payload["branch"], "main");
        assert_eq!(payload["head"], "0123456789abcdef0123456789abcdef01234567");
    }

    #[test]
    fn pool_create_retries_an_empty_branch_list() {
        // A just-generated repo lists no branches for a variable
        // window after generate: the first read comes back empty
        // and the second lists the branch, so the create succeeds
        // instead of failing on the empty list.
        let scmsync = "https://example.com/pool/new-package#main";
        let branches = format!("[{}]", pool_branch_body());
        let http = FakeHttp::new()
            .with_get_error(
                "https://example.com/api/v1/repos/pool/new-package",
                ErrorKind::NotFound,
            )
            .with_post(
                "https://example.com/api/v1/repos/pool/new_package/generate",
                &pool_created_repo_body(),
            )
            .with_get_error(
                "https://example.com/api/v1/repos/pool/new-package/branches/main",
                ErrorKind::NotFound,
            )
            .with_get_sequence(
                "https://example.com/api/v1/repos/pool/new-package/branches?page=1&limit=50",
                &["[]", &branches],
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/_meta",
                &pool_project_meta(),
            )
            .with_get_error_sequence(
                "https://api.opensuse.org/source/home:alice/new-package/_meta",
                &[ErrorKind::NotFound],
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/new-package/_meta",
                &pool_package_meta(scmsync),
            )
            .with_put(
                "https://api.opensuse.org/source/home:alice/new-package/_meta",
                r#"<status code="ok"/>"#,
            );
        let (obs, gitea) = pool_clients(&http);
        let (payload, _) = pool_create(&gitea, &obs, &pool_args(), &DryRun::new(false)).unwrap();
        assert_eq!(payload["branch"], "main");
        assert_eq!(payload["head"], "0123456789abcdef0123456789abcdef01234567");
    }

    #[test]
    fn pool_create_refuses_an_existing_pool_repo() {
        let http = FakeHttp::new().with_get(
            "https://example.com/api/v1/repos/pool/new-package",
            &pool_created_repo_body(),
        );
        let (obs, gitea) = pool_clients(&http);
        let err = pool_create(&gitea, &obs, &pool_args(), &DryRun::new(false)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(http.post_calls().is_empty());
        assert!(http.put_calls().is_empty());
    }

    #[test]
    fn pool_create_generate_error_keeps_the_typed_status_when_the_probe_finds_the_repo() {
        // The generate failed with a 403, but the probe finds the
        // repo already created: the rebuilt error keeps the typed
        // status instead of dropping it.
        let http = FakeHttp::new().with_get(
            "https://example.com/api/v1/repos/pool/new-package",
            &pool_created_repo_body(),
        );
        let (_obs, gitea) = pool_clients(&http);
        let err = GeectlError::new(ErrorKind::AuthFailed, "canned 403").with_status(403);
        let rebuilt = pool_create_generate_error(&gitea, "pool", "new-package", err);
        assert_eq!(rebuilt.kind(), ErrorKind::AuthFailed);
        assert_eq!(rebuilt.status(), Some(403));
        assert!(
            rebuilt.context.contains("creation failed after creating"),
            "got {}",
            rebuilt.context
        );
    }

    #[test]
    fn pool_create_permission_denied_carries_the_ask_facts() {
        let http = FakeHttp::new()
            .with_get_error(
                "https://example.com/api/v1/repos/pool/new-package",
                ErrorKind::NotFound,
            )
            .with_post_error_status(
                "https://example.com/api/v1/repos/pool/new_package/generate",
                ErrorKind::AuthFailed,
                403,
            );
        let (obs, gitea) = pool_clients(&http);
        let err = pool_create(&gitea, &obs, &pool_args(), &DryRun::new(false)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AuthFailed);
        assert_eq!(err.exit_code(), 4);
        // The rebuilt 403 keeps its typed status: a downstream
        // status check sees the 403, not `None`.
        assert_eq!(err.status(), Some(403));
        // The context carries the facts the ask needs: the
        // package, the template, and the missing permission.
        assert!(
            err.context.contains("pool/new-package"),
            "got {}",
            err.context
        );
        assert!(
            err.context.contains("pool/new_package"),
            "got {}",
            err.context
        );
        assert!(
            err.context.contains("lacks permission"),
            "got {}",
            err.context
        );
        // The remediation carries the request venue, not the
        // kind's generic "check the credentials".
        let remediation = err.remediation();
        assert!(remediation.contains("admin team"), "got {remediation}");
        assert!(remediation.contains("Release Team"), "got {remediation}");
        assert!(!remediation.contains("credentials"), "got {remediation}");
        let rendered = err.to_json();
        assert_eq!(rendered["error"]["code"], "auth_failed");
        assert!(rendered["error"]["remediation"]
            .as_str()
            .unwrap()
            .contains("admin team"));
        // No OBS package was created: the refusal happened at the
        // Gitea generate, before any OBS write.
        assert!(http.put_calls().is_empty());
    }

    #[test]
    fn pool_create_permission_denied_401_keeps_the_credentials_remediation() {
        // A 401 is a bad token, not a missing permission: the
        // generate failing on credentials keeps the kind's generic
        // remediation, never the admin-team ask.
        let http = FakeHttp::new()
            .with_get_error(
                "https://example.com/api/v1/repos/pool/new-package",
                ErrorKind::NotFound,
            )
            .with_post_error_status(
                "https://example.com/api/v1/repos/pool/new_package/generate",
                ErrorKind::AuthFailed,
                401,
            );
        let (obs, gitea) = pool_clients(&http);
        let err = pool_create(&gitea, &obs, &pool_args(), &DryRun::new(false)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AuthFailed);
        assert_eq!(err.exit_code(), 4);
        let remediation = err.remediation();
        assert!(remediation.contains("credentials"), "got {remediation}");
        assert!(!remediation.contains("admin team"), "got {remediation}");
    }

    #[test]
    fn pool_create_permission_denied_pool_org_case_insensitive() {
        // `--org Pool` is the pool org: the remediation still asks
        // for the pool package, never a bare repository.
        let http = FakeHttp::new()
            .with_get_error(
                "https://example.com/api/v1/repos/Pool/new-package",
                ErrorKind::NotFound,
            )
            .with_post_error_status(
                "https://example.com/api/v1/repos/pool/new_package/generate",
                ErrorKind::AuthFailed,
                403,
            );
        let (obs, gitea) = pool_clients(&http);
        let args = PoolCreateArgs {
            org: Some("Pool".to_string()),
            ..pool_args()
        };
        let err = pool_create(&gitea, &obs, &args, &DryRun::new(false)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AuthFailed);
        let remediation = err.remediation();
        assert!(
            remediation.contains("requesting the pool repository"),
            "got {remediation}"
        );
        assert!(remediation.contains("pool package"), "got {remediation}");
    }

    #[test]
    fn pool_create_read_back_auth_failed_names_the_created_repo() {
        // The generate 201s without a default branch, so the
        // read-back runs — and the read fails with AuthFailed:
        // the repo was created, so the error must name it, not
        // the creation ask.
        let generated_without_branch = r#"{"id": 7, "owner": {"login": "pool"}, "name": "new-package", "full_name": "pool/new-package", "description": "A new package", "empty": false, "private": false, "fork": false, "parent": null, "html_url": "https://example.com/pool/new-package", "ssh_url": "gitea@example.com:pool/new-package.git", "clone_url": "https://example.com/pool/new-package.git", "default_branch": "", "created_at": "2026-11-21T00:00:00Z"}"#;
        let http = FakeHttp::new()
            .with_get_error_sequence(
                "https://example.com/api/v1/repos/pool/new-package",
                &[ErrorKind::NotFound, ErrorKind::AuthFailed],
            )
            .with_post(
                "https://example.com/api/v1/repos/pool/new_package/generate",
                generated_without_branch,
            );
        let (obs, gitea) = pool_clients(&http);
        let err = pool_create(&gitea, &obs, &pool_args(), &DryRun::new(false)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AuthFailed);
        // The exclusion matches on this typed flag, never on the
        // context string.
        assert!(err.creation_proven());
        assert!(
            err.context
                .contains("could not be read back after creation"),
            "got {}",
            err.context
        );
        // The read-back error, not the creation ask: its
        // remediation is the kind's generic "check the
        // credentials", never the admin-team venue.
        let remediation = err.remediation();
        assert!(remediation.contains("credentials"), "got {remediation}");
        assert!(!remediation.contains("admin team"), "got {remediation}");
    }

    #[test]
    fn pool_create_refuses_a_bad_template_coordinate() {
        let http = FakeHttp::new();
        let (obs, gitea) = pool_clients(&http);
        let mut args = pool_args();
        args.template = Some("pool".to_string());
        let err = pool_create(&gitea, &obs, &args, &DryRun::new(false)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(http.get_calls().is_empty());
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn pool_create_refuses_a_verify_mismatch() {
        // The package's meta names another repo after creation:
        // the verify fails closed instead of reporting git-backed.
        let http = FakeHttp::new()
            .with_get_error(
                "https://example.com/api/v1/repos/pool/new-package",
                ErrorKind::NotFound,
            )
            .with_post(
                "https://example.com/api/v1/repos/pool/new_package/generate",
                &pool_created_repo_body(),
            )
            .with_get(
                "https://example.com/api/v1/repos/pool/new-package/branches?page=1&limit=50",
                &format!("[{}]", pool_branch_body()),
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/_meta",
                &pool_project_meta(),
            )
            .with_get_error_sequence(
                "https://api.opensuse.org/source/home:alice/new-package/_meta",
                &[ErrorKind::NotFound],
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/new-package/_meta",
                &pool_package_meta("https://example.com/pool/other-package.git#main"),
            )
            .with_put(
                "https://api.opensuse.org/source/home:alice/new-package/_meta",
                r#"<status code="ok"/>"#,
            );
        let (obs, gitea) = pool_clients(&http);
        let err = pool_create(&gitea, &obs, &pool_args(), &DryRun::new(false)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
    }

    /// The generate response for the created repo with the default
    /// branch left empty (the 201 case): the caller reads the repo
    /// back to get it.
    fn pool_created_repo_body_empty_branch() -> String {
        r#"{"id": 7, "owner": {"login": "pool"}, "name": "new-package", "full_name": "pool/new-package", "description": "A new package", "empty": false, "private": false, "fork": false, "parent": null, "html_url": "https://example.com/pool/new-package", "ssh_url": "gitea@example.com:pool/new-package.git", "clone_url": "https://example.com/pool/new-package.git", "default_branch": "", "created_at": "2026-11-21T00:00:00Z"}"#.to_string()
    }

    #[test]
    fn pool_create_verify_failure_names_the_package_leftover() {
        // The verify read fails after the package was created: the
        // repo and the package are both left behind, so the error
        // must name both — naming only the repo loops forever,
        // because the re-run refuses at the package's own
        // existence check.
        let scmsync = "https://example.com/pool/new-package#main";
        let http = FakeHttp::new()
            .with_get_error(
                "https://example.com/api/v1/repos/pool/new-package",
                ErrorKind::NotFound,
            )
            .with_post(
                "https://example.com/api/v1/repos/pool/new_package/generate",
                &pool_created_repo_body(),
            )
            .with_get(
                "https://example.com/api/v1/repos/pool/new-package/branches?page=1&limit=50",
                &format!("[{}]", pool_branch_body()),
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/_meta",
                &pool_project_meta(),
            )
            .with_get_error_sequence(
                "https://api.opensuse.org/source/home:alice/new-package/_meta",
                &[ErrorKind::NotFound, ErrorKind::ServerError],
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/new-package/_meta",
                &pool_package_meta(scmsync),
            )
            .with_put(
                "https://api.opensuse.org/source/home:alice/new-package/_meta",
                r#"<status code="ok"/>"#,
            );
        let (obs, gitea) = pool_clients(&http);
        let err = pool_create(&gitea, &obs, &pool_args(), &DryRun::new(false)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
        let message = err.to_string();
        assert!(
            message.contains("OBS package home:alice/new-package"),
            "message: {message}"
        );
        assert!(
            message.contains("delete the repository and the package and re-run"),
            "message: {message}"
        );
    }

    #[test]
    fn pool_create_verify_read_failure_names_the_package_without_a_probe_read() {
        // The verification read fails after the create made the
        // package, and the failure carries that as a typed flag
        // from the wrap site — so the package is named with no
        // probe read spent on it. The probe never runs here: the
        // early return on the flag skips it, so the test pins that
        // no probe read happens, not probe-failure coverage.
        let http = FakeHttp::new()
            .with_get_error(
                "https://example.com/api/v1/repos/pool/new-package",
                ErrorKind::NotFound,
            )
            .with_post(
                "https://example.com/api/v1/repos/pool/new_package/generate",
                &pool_created_repo_body(),
            )
            .with_get(
                "https://example.com/api/v1/repos/pool/new-package/branches?page=1&limit=50",
                &format!("[{}]", pool_branch_body()),
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/_meta",
                &pool_project_meta(),
            )
            .with_get_error_sequence(
                "https://api.opensuse.org/source/home:alice/new-package/_meta",
                &[
                    ErrorKind::NotFound,
                    ErrorKind::ServerError,
                    ErrorKind::ServerError,
                ],
            )
            .with_put(
                "https://api.opensuse.org/source/home:alice/new-package/_meta",
                r#"<status code="ok"/>"#,
            );
        let (obs, gitea) = pool_clients(&http);
        let err = pool_create(&gitea, &obs, &pool_args(), &DryRun::new(false)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
        let message = err.to_string();
        assert!(
            message.contains("OBS package home:alice/new-package"),
            "message: {message}"
        );
        assert!(
            message.contains("delete the repository and the package and re-run"),
            "message: {message}"
        );

        // No probe read is spent on the package: the existence
        // check and the verification read are the only two reads
        // of the package meta.
        let package_meta_url = "https://api.opensuse.org/source/home:alice/new-package/_meta";
        let package_reads = http
            .get_calls()
            .iter()
            .filter(|(url, _)| url.as_str() == package_meta_url)
            .count();
        assert_eq!(package_reads, 2, "the probe never runs");
    }

    #[test]
    fn pool_create_verify_mismatch_names_the_package_without_a_probe_read() {
        // The verification read returns a meta naming another
        // repo, and the failure already carries the package as a
        // typed flag from the wrap site — so the package is named
        // anyway, and the caller's probe is never reached. The
        // probe-failure path is covered by the ambiguous-failure
        // test below; this test pins that no probe read happens.
        let mismatched = pool_package_meta("https://example.com/pool/other-package.git#main");
        let http = FakeHttp::new()
            .with_get_error(
                "https://example.com/api/v1/repos/pool/new-package",
                ErrorKind::NotFound,
            )
            .with_post(
                "https://example.com/api/v1/repos/pool/new_package/generate",
                &pool_created_repo_body(),
            )
            .with_get(
                "https://example.com/api/v1/repos/pool/new-package/branches?page=1&limit=50",
                &format!("[{}]", pool_branch_body()),
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/_meta",
                &pool_project_meta(),
            )
            .with_get_error_sequence(
                "https://api.opensuse.org/source/home:alice/new-package/_meta",
                &[ErrorKind::NotFound],
            )
            .with_get_sequence(
                "https://api.opensuse.org/source/home:alice/new-package/_meta",
                &[mismatched.as_str()],
            )
            .with_put(
                "https://api.opensuse.org/source/home:alice/new-package/_meta",
                r#"<status code="ok"/>"#,
            );
        let (obs, gitea) = pool_clients(&http);
        let err = pool_create(&gitea, &obs, &pool_args(), &DryRun::new(false)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
        let message = err.to_string();
        assert!(
            message.contains("OBS package home:alice/new-package"),
            "message: {message}"
        );
        assert!(
            message.contains("delete the repository and the package and re-run"),
            "message: {message}"
        );

        // No probe read is spent on the package: the existence
        // check and the verification read are the only two reads
        // of the package meta.
        let package_meta_url = "https://api.opensuse.org/source/home:alice/new-package/_meta";
        let package_reads = http
            .get_calls()
            .iter()
            .filter(|(url, _)| url.as_str() == package_meta_url)
            .count();
        assert_eq!(package_reads, 2, "the probe never runs");
    }

    #[test]
    fn pool_create_ambiguous_create_failure_names_the_package_that_may_exist() {
        // The package create fails ambiguously — the PUT may have
        // applied while its response was lost — and the caller's
        // probe fails too: the error must still name the package
        // that may exist, with the remedy, rather than naming
        // only the repo and looping at the package's own
        // existence check on re-run.
        let http = FakeHttp::new()
            .with_get_error(
                "https://example.com/api/v1/repos/pool/new-package",
                ErrorKind::NotFound,
            )
            .with_post(
                "https://example.com/api/v1/repos/pool/new_package/generate",
                &pool_created_repo_body(),
            )
            .with_get(
                "https://example.com/api/v1/repos/pool/new-package/branches?page=1&limit=50",
                &format!("[{}]", pool_branch_body()),
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/_meta",
                &pool_project_meta(),
            )
            .with_get_error_sequence(
                "https://api.opensuse.org/source/home:alice/new-package/_meta",
                &[ErrorKind::NotFound, ErrorKind::ServerError],
            )
            .with_put_error_sequence(
                "https://api.opensuse.org/source/home:alice/new-package/_meta",
                &[ErrorKind::ServerError],
            );
        let (obs, gitea) = pool_clients(&http);
        let err = pool_create(&gitea, &obs, &pool_args(), &DryRun::new(false)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
        let message = err.to_string();
        assert!(
            message.contains("OBS package home:alice/new-package"),
            "message: {message}"
        );
        assert!(
            message.contains("may have been created"),
            "message: {message}"
        );
        assert!(
            message.contains("delete the repository and the package if it exists and re-run"),
            "message: {message}"
        );
        assert!(
            !message.contains("delete the repository and the package and re-run"),
            "message: {message}"
        );
    }

    #[test]
    fn pool_create_git_managed_project_failure_names_only_the_repo() {
        // The project is managed in git, so the package create is
        // refused before any mutation — and the probe finds no
        // package. The error must name only the repo: this run
        // created no package, so none may be named as one that may
        // exist.
        let http = FakeHttp::new()
            .with_get_error(
                "https://example.com/api/v1/repos/pool/new-package",
                ErrorKind::NotFound,
            )
            .with_post(
                "https://example.com/api/v1/repos/pool/new_package/generate",
                &pool_created_repo_body(),
            )
            .with_get(
                "https://example.com/api/v1/repos/pool/new-package/branches?page=1&limit=50",
                &format!("[{}]", pool_branch_body()),
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/_meta",
                "<project name=\"home:alice\"><title>home</title><description>home</description><scmsync><url>https://example.com/pool/other.git</url></scmsync></project>",
            )
            .with_get_error(
                "https://api.opensuse.org/source/home:alice/new-package/_meta",
                ErrorKind::NotFound,
            );
        let (obs, gitea) = pool_clients(&http);
        let err = pool_create(&gitea, &obs, &pool_args(), &DryRun::new(false)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        let message = err.to_string();
        assert!(
            message.contains("delete the repository and re-run"),
            "message: {message}"
        );
        assert!(!message.contains("OBS package"), "message: {message}");
        assert!(
            !message.contains("may have been created"),
            "message: {message}"
        );
    }

    #[test]
    fn pool_create_branch_failure_names_only_the_repo() {
        // The branch list comes back empty before any package
        // exists: only the repo is left behind, so the error names
        // only the repo.
        let http = FakeHttp::new()
            .with_get_error(
                "https://example.com/api/v1/repos/pool/new-package",
                ErrorKind::NotFound,
            )
            .with_post(
                "https://example.com/api/v1/repos/pool/new_package/generate",
                &pool_created_repo_body(),
            )
            .with_get(
                "https://example.com/api/v1/repos/pool/new-package/branches?page=1&limit=50",
                "[]",
            )
            .with_get_error(
                "https://api.opensuse.org/source/home:alice/new-package/_meta",
                ErrorKind::NotFound,
            );
        let (obs, gitea) = pool_clients(&http);
        let err = pool_create(&gitea, &obs, &pool_args(), &DryRun::new(false)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
        let message = err.to_string();
        assert!(
            message.contains("delete the repository and re-run"),
            "message: {message}"
        );
        assert!(!message.contains("OBS package"), "message: {message}");
        assert!(
            message.contains("the branch list came back empty"),
            "message: {message}"
        );
    }

    #[test]
    fn pool_create_generate_read_back_failure_names_the_repo() {
        // The generate 201 leaves the default branch empty, and
        // the read-back fails: the repo is left behind, so the
        // error must name it — the bare generate error never says.
        let http = FakeHttp::new()
            .with_get_error_sequence(
                "https://example.com/api/v1/repos/pool/new-package",
                &[ErrorKind::NotFound, ErrorKind::ServerError],
            )
            .with_get(
                "https://example.com/api/v1/repos/pool/new-package",
                &pool_created_repo_body(),
            )
            .with_post(
                "https://example.com/api/v1/repos/pool/new_package/generate",
                &pool_created_repo_body_empty_branch(),
            );
        let (obs, gitea) = pool_clients(&http);
        let err = pool_create(&gitea, &obs, &pool_args(), &DryRun::new(false)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
        let message = err.to_string();
        assert!(
            message.contains("could not be read back after creation"),
            "message: {message}"
        );
        assert!(
            message.contains("delete the repository and re-run"),
            "message: {message}"
        );
        // The read-back error already carries the remedy: wrapping
        // it again would print it twice.
        assert_eq!(
            message.matches("delete the repository and re-run").count(),
            1,
            "message: {message}"
        );
    }

    #[test]
    fn pool_create_generate_read_back_failure_names_the_repo_even_when_the_probe_fails() {
        // The read-back and the caller's probe both hit the same
        // failing read, so the probe cannot confirm the repo — but
        // the generate already created it, and the error says so.
        let http = FakeHttp::new()
            .with_get_error_sequence(
                "https://example.com/api/v1/repos/pool/new-package",
                &[
                    ErrorKind::NotFound,
                    ErrorKind::ServerError,
                    ErrorKind::ServerError,
                ],
            )
            .with_post(
                "https://example.com/api/v1/repos/pool/new_package/generate",
                &pool_created_repo_body_empty_branch(),
            );
        let (obs, gitea) = pool_clients(&http);
        let err = pool_create(&gitea, &obs, &pool_args(), &DryRun::new(false)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
        let message = err.to_string();
        assert!(
            message.contains("could not be read back after creation"),
            "message: {message}"
        );
        assert!(message.contains("pool/new-package"), "message: {message}");
        // The read-back proves the repo was created: a failed probe
        // must not downgrade it to "may have been created".
        assert!(
            !message.contains("may have been created"),
            "message: {message}"
        );
    }

    #[test]
    fn pool_create_generate_template_missing_names_no_leftover() {
        // A missing template creates nothing: the probe finds no
        // repo, so the original error stands unchanged.
        let http = FakeHttp::new()
            .with_get_error(
                "https://example.com/api/v1/repos/pool/new-package",
                ErrorKind::NotFound,
            )
            .with_post_error(
                "https://example.com/api/v1/repos/pool/new_package/generate",
                ErrorKind::NotFound,
            );
        let (obs, gitea) = pool_clients(&http);
        let err = pool_create(&gitea, &obs, &pool_args(), &DryRun::new(false)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
        assert!(
            !err.to_string().contains("delete the repository"),
            "message: {}",
            err
        );
    }

    #[test]
    fn pool_create_generate_conflict_names_the_target_repo() {
        // A concurrent create lands between the pre-check and the
        // generate: the 409 names only the template's generate
        // endpoint, so the error must name the target repo and the
        // remedy itself.
        let http = FakeHttp::new()
            .with_get_error(
                "https://example.com/api/v1/repos/pool/new-package",
                ErrorKind::NotFound,
            )
            .with_post_error(
                "https://example.com/api/v1/repos/pool/new_package/generate",
                ErrorKind::AlreadyExists,
            );
        let (obs, gitea) = pool_clients(&http);
        let err = pool_create(&gitea, &obs, &pool_args(), &DryRun::new(false)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AlreadyExists);
        let message = err.to_string();
        assert!(
            message.contains("Gitea repository pool/new-package already exists"),
            "message: {message}"
        );
        assert!(
            message.contains("delete the repository and re-run"),
            "message: {message}"
        );
    }

    #[test]
    fn pool_create_generate_failure_names_the_repo_that_may_exist_even_when_the_probe_fails() {
        // The generate fails after the server may have created the
        // repo, and the probe fails as well: the error must still
        // say a repo may exist at the target coordinate, with the
        // remedy.
        let http = FakeHttp::new()
            .with_get_error_sequence(
                "https://example.com/api/v1/repos/pool/new-package",
                &[ErrorKind::NotFound, ErrorKind::ServerError],
            )
            .with_post_error(
                "https://example.com/api/v1/repos/pool/new_package/generate",
                ErrorKind::ServerError,
            );
        let (obs, gitea) = pool_clients(&http);
        let err = pool_create(&gitea, &obs, &pool_args(), &DryRun::new(false)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
        let message = err.to_string();
        assert!(
            message.contains("Gitea repository pool/new-package"),
            "message: {message}"
        );
        assert!(
            message.contains("may have been created"),
            "message: {message}"
        );
        assert!(
            message.contains("delete it if it exists and re-run"),
            "message: {message}"
        );
    }

    #[test]
    fn pool_create_empty_template_names_the_missing_branch() {
        // The generated repo has no default branch: the template
        // appears to carry no commits. The error says so directly
        // instead of reporting an empty branch name — hedged,
        // because the server may simply not have reported a
        // default branch yet.
        let http = FakeHttp::new()
            .with_get_error_sequence(
                "https://example.com/api/v1/repos/pool/new-package",
                &[ErrorKind::NotFound],
            )
            .with_post(
                "https://example.com/api/v1/repos/pool/new_package/generate",
                &pool_created_repo_body_empty_branch(),
            )
            .with_get(
                "https://example.com/api/v1/repos/pool/new-package",
                &pool_created_repo_body_empty_branch(),
            )
            .with_get_error(
                "https://api.opensuse.org/source/home:alice/new-package/_meta",
                ErrorKind::NotFound,
            );
        let (obs, gitea) = pool_clients(&http);
        let err = pool_create(&gitea, &obs, &pool_args(), &DryRun::new(false)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
        let message = err.to_string();
        assert!(
            message.contains("has no default branch"),
            "message: {message}"
        );
        assert!(
            message.contains("the template appears to carry no commits"),
            "message: {message}"
        );
        assert!(
            !message.contains("the template carries no commits"),
            "message: {message}"
        );
        assert!(
            message.contains("delete the repository and re-run"),
            "message: {message}"
        );
    }

    #[test]
    fn gitea_team_commands_parse() {
        match parse(&["geectl", "gitea", "team-list", "--org", "pool"]) {
            GiteaCommand::TeamList { org } => assert_eq!(org, "pool"),
            _ => panic!("wrong variant"),
        }
        match parse(&["geectl", "gitea", "team-list-members", "7"]) {
            GiteaCommand::TeamListMembers { id } => assert_eq!(id, 7),
            _ => panic!("wrong variant"),
        }
        match parse(&["geectl", "gitea", "team-member-get", "7", "fbui"]) {
            GiteaCommand::TeamMemberGet { id, user } => {
                assert_eq!(id, 7);
                assert_eq!(user, "fbui");
            }
            _ => panic!("wrong variant"),
        }
    }

    fn sample_team(id: i64, name: &str, permission: GiteaAccessMode) -> GiteaTeam {
        GiteaTeam {
            id,
            name: name.to_string(),
            description: String::new(),
            organization: Some(GiteaTeamOrg {
                name: "pool".to_string(),
            }),
            permission,
            units: vec![],
            units_map: Default::default(),
            includes_all_repositories: false,
            can_create_org_repo: false,
        }
    }

    #[test]
    fn team_list_result_renders_a_table_and_carries_ids() {
        let teams = vec![
            sample_team(7, "factory-team", GiteaAccessMode::None),
            sample_team(8, "reviewers", GiteaAccessMode::Read),
        ];
        let (payload, text) = team_list_result("pool", &teams);
        assert_eq!(payload["org"], json!("pool"));
        assert_eq!(payload["teams"][0]["id"], json!(7));
        assert_eq!(payload["teams"][0]["name"], json!("factory-team"));
        assert_eq!(payload["teams"][0]["organization"], json!("pool"));
        assert_eq!(payload["teams"][0]["permission"], json!("none"));
        assert_eq!(payload["teams"][1]["id"], json!(8));
        assert_eq!(payload["teams"][1]["permission"], json!("read"));
        assert_eq!(
            text,
            "org: pool\nID NAME         PERMISSION\n7  factory-team none\n8  reviewers    read"
        );
    }

    #[test]
    fn team_list_result_strips_terminal_controls_from_name_and_permission() {
        // The name is server free text and an unknown permission
        // reads back verbatim: the JSON arm carries both as the
        // server sent them, while the text render strips them and
        // flattens newlines so the table keeps one line per team.
        let teams = vec![sample_team(
            7,
            "fa\u{1b}[2Jctory\nteam",
            GiteaAccessMode::Unknown("o\u{202e}wner".to_string()),
        )];
        let (payload, text) = team_list_result("pool", &teams);
        assert_eq!(payload["teams"][0]["name"], json!("fa\u{1b}[2Jctory\nteam"));
        assert_eq!(payload["teams"][0]["permission"], json!("o\u{202e}wner"));
        assert!(!text.contains('\u{1b}'), "text: {text}");
        assert!(!text.contains('\u{202e}'), "text: {text}");
        assert_eq!(
            text,
            "org: pool\nID NAME             PERMISSION\n7  fa…[2Jctory team o…wner"
        );
        assert_eq!(text.lines().count(), 3, "text: {text}");
    }

    #[test]
    fn team_list_result_empty_is_no_teams() {
        let (payload, text) = team_list_result("pool", &[]);
        assert_eq!(payload["teams"], json!([]));
        assert_eq!(text, "org: pool\nno teams");
    }

    #[test]
    fn team_members_result_renders_one_login_per_line() {
        let members = vec![
            GiteaOwner {
                login: "alice".to_string(),
            },
            GiteaOwner {
                login: "bob".to_string(),
            },
        ];
        let (payload, text) = team_members_result(7, &members);
        assert_eq!(payload["team_id"], json!(7));
        assert_eq!(payload["members"], json!(["alice", "bob"]));
        assert_eq!(text, "team: 7\nalice\nbob");
    }

    #[test]
    fn team_members_result_strips_terminal_controls_from_logins() {
        // Logins are server strings: the JSON arm carries them
        // verbatim, while the text render strips escape sequences
        // and flattens newlines so one login cannot inject a line.
        let members = vec![
            GiteaOwner {
                login: "a\u{1b}[2Jlice".to_string(),
            },
            GiteaOwner {
                login: "b\u{202e}ob\r\nforged".to_string(),
            },
        ];
        let (payload, text) = team_members_result(7, &members);
        assert_eq!(
            payload["members"],
            json!(["a\u{1b}[2Jlice", "b\u{202e}ob\r\nforged"])
        );
        assert!(!text.contains('\u{1b}'), "text: {text}");
        assert!(!text.contains('\u{202e}'), "text: {text}");
        assert!(!text.contains('\r'), "text: {text}");
        assert_eq!(text, "team: 7\na…[2Jlice\nb…ob… forged");
    }

    #[test]
    fn team_members_result_empty_is_no_members() {
        let (payload, text) = team_members_result(7, &[]);
        assert_eq!(payload["members"], json!([]));
        assert_eq!(text, "team: 7\nno members");
    }

    #[test]
    fn team_member_result_states_the_membership() {
        let (payload, text) = team_member_result(
            7,
            &GiteaOwner {
                login: "fbui".to_string(),
            },
        );
        assert_eq!(payload["team_id"], json!(7));
        assert_eq!(payload["login"], json!("fbui"));
        assert_eq!(text, "team: 7 member: fbui");
    }

    #[test]
    fn team_member_result_strips_terminal_controls_from_login() {
        // The login is a server string: the JSON arm carries it
        // verbatim, while the text render strips escape sequences
        // and flattens the newline to one line.
        let (payload, text) = team_member_result(
            7,
            &GiteaOwner {
                login: "f\u{1b}[2Jbui\nforged".to_string(),
            },
        );
        assert_eq!(payload["login"], json!("f\u{1b}[2Jbui\nforged"));
        assert_eq!(text, "team: 7 member: f…[2Jbui forged");
    }

    fn maintainership_fixture() -> Maintainership {
        Maintainership {
            version: "1.0".to_string(),
            project: MaintainerInfo {
                users: vec!["alice".to_string()],
                groups: vec!["team".to_string()],
            },
            packages: [
                (
                    "package1".to_string(),
                    MaintainerInfo {
                        users: vec!["bob".to_string()],
                        groups: vec!["pkg1-group".to_string()],
                    },
                ),
                (
                    "package2".to_string(),
                    MaintainerInfo {
                        users: vec!["charlie".to_string()],
                        groups: vec![],
                    },
                ),
            ]
            .into_iter()
            .collect(),
        }
    }

    #[test]
    fn maintainers_result_renders_project_and_package_lines() {
        let (payload, text) = maintainers_result("pool", "systemd", &maintainership_fixture());
        assert_eq!(payload["owner"], json!("pool"));
        assert_eq!(payload["repo"], json!("systemd"));
        assert_eq!(payload["version"], json!("1.0"));
        assert_eq!(payload["project"]["users"], json!(["alice"]));
        assert_eq!(payload["project"]["groups"], json!(["team"]));
        assert_eq!(
            payload["packages"]["package1"]["groups"],
            json!(["pkg1-group"])
        );
        assert_eq!(payload["packages"]["package2"]["users"], json!(["charlie"]));
        assert_eq!(
            text,
            "owner: pool repo: systemd\nproject: alice, @team\npackage1: bob, @pkg1-group\npackage2: charlie"
        );
    }

    #[test]
    fn maintainers_result_empty_is_no_maintainers() {
        let empty = Maintainership {
            version: "1.0".to_string(),
            project: MaintainerInfo::default(),
            packages: Default::default(),
        };
        let (payload, text) = maintainers_result("pool", "systemd", &empty);
        assert_eq!(payload["packages"], json!({}));
        assert_eq!(text, "owner: pool repo: systemd\nno maintainers");
    }

    #[test]
    fn render_repository_shows_push_when_permissions_present() {
        let mut repo = sample_repository();
        repo.permissions = Some(GiteaPermissions {
            admin: false,
            push: true,
            pull: true,
        });
        let text = render_repository(&repo);
        assert!(
            text.contains("push: yes"),
            "text misses the push line: {text}"
        );
    }

    #[test]
    fn render_repository_without_permissions_has_no_push_line() {
        let text = render_repository(&sample_repository());
        assert!(
            !text.contains("push:"),
            "text names push without permissions: {text}"
        );
    }

    #[test]
    fn repository_json_carries_permissions_when_present() {
        let mut repo = sample_repository();
        repo.permissions = Some(GiteaPermissions {
            admin: true,
            push: false,
            pull: true,
        });
        let payload = gitea_repository_json(&repo);
        assert_eq!(payload["permissions"]["admin"], json!(true));
        assert_eq!(payload["permissions"]["push"], json!(false));
        assert_eq!(payload["permissions"]["pull"], json!(true));
    }

    #[test]
    fn repository_json_permissions_is_null_when_absent() {
        let payload = gitea_repository_json(&sample_repository());
        assert_eq!(payload["permissions"], json!(null));
    }

    fn sample_status() -> GiteaCommitStatus {
        GiteaCommitStatus {
            id: 1,
            state: "success".to_string(),
            target_url: "https://ci.example.org/1".to_string(),
            description: "Build succeeded".to_string(),
            context: "obs".to_string(),
            creator: None,
            created_at: "2026-11-25T00:00:00Z".to_string(),
            updated_at: "2026-11-25T00:01:00Z".to_string(),
        }
    }

    #[test]
    fn commit_status_json_carries_the_status_fields() {
        let payload = commit_status_json(&sample_status());
        assert_eq!(payload["id"], json!(1));
        assert_eq!(payload["state"], json!("success"));
        assert_eq!(payload["context"], json!("obs"));
        assert_eq!(payload["target_url"], json!("https://ci.example.org/1"));
        assert_eq!(payload["description"], json!("Build succeeded"));
        assert_eq!(payload["creator"], json!(null));
    }

    /// The OBS-side pool-repo deletion guard, against a FakeHttp
    /// ObsClient: Factory presence and maintained instances.
    fn obs_client(http: &FakeHttp) -> ObsClient<'_> {
        ObsClient::with_credentials(http, basic_credentials()).unwrap()
    }

    fn factory_meta_url(package: &str) -> String {
        format!("https://api.opensuse.org/source/openSUSE:Factory/{package}/_meta")
    }

    fn maintained_instances_url(package: &str) -> String {
        format!(
            "https://api.opensuse.org/source?cmd=branch&attribute=OBS%3AMaintained&update_project_attribute=OBS%3AUpdateProject&package={package}&dryrun=1"
        )
    }

    /// The transport-shaped 404 context for the maintained
    /// dry-run: the URL, the status, and the server's diagnosis.
    fn maintained_not_found_context(package: &str, diagnosis: &str) -> String {
        format!(
            "{} returned 404: {diagnosis}",
            maintained_instances_url(package)
        )
    }

    fn factory_meta(package: &str) -> String {
        format!(
            "<package name=\"{package}\" project=\"openSUSE:Factory\"><title>{package}</title><description>d</description></package>"
        )
    }

    fn maintained_report() -> &'static str {
        "<collection><package project=\"openSUSE:Leap:15.6:Update\" package=\"foo\"><devel project=\"devel:languages:python\" package=\"foo\" /><target project=\"home:alice:branches:OBS_Maintained:foo\" package=\"foo.openSUSE:Leap:15.6:Update\" /></package></collection>"
    }

    #[test]
    fn pool_delete_guard_refuses_when_in_factory() {
        let http = FakeHttp::new()
            .with_get(&factory_meta_url("foo"), &factory_meta("foo"))
            .with_post(
                &maintained_instances_url("foo"),
                "<collection></collection>",
            );
        let err = refuse_pool_repo_delete_if_shipped(
            &obs_client(&http),
            "foo",
            ShippedHistoryGuardBypass::Enforce,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        // One blocker, naming the Factory project: the refusal is
        // structural, not a wording match on the rendered message.
        let blockers = err.refusal_blockers();
        assert_eq!(blockers.len(), 1);
        assert!(
            blockers[0].contains("openSUSE:Factory"),
            "blockers: {blockers:?}"
        );
    }

    #[test]
    fn pool_delete_guard_passes_when_dropped_and_unmaintained() {
        let http = FakeHttp::new()
            .with_get_error(&factory_meta_url("foo"), ErrorKind::NotFound)
            .with_post(
                &maintained_instances_url("foo"),
                "<collection></collection>",
            );
        refuse_pool_repo_delete_if_shipped(
            &obs_client(&http),
            "foo",
            ShippedHistoryGuardBypass::Enforce,
        )
        .unwrap();
    }

    #[test]
    fn pool_delete_guard_refuses_when_in_maintained_instance() {
        let http = FakeHttp::new()
            .with_get_error(&factory_meta_url("foo"), ErrorKind::NotFound)
            .with_post(&maintained_instances_url("foo"), maintained_report());
        let err = refuse_pool_repo_delete_if_shipped(
            &obs_client(&http),
            "foo",
            ShippedHistoryGuardBypass::Enforce,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        let blockers = err.refusal_blockers();
        assert_eq!(blockers.len(), 1);
        assert!(
            blockers[0].contains("openSUSE:Leap:15.6:Update"),
            "blockers: {blockers:?}"
        );
    }

    #[test]
    fn pool_delete_guard_names_every_blocker() {
        // In Factory and shipped on a maintained product: one
        // refusal names both, not just the first check.
        let http = FakeHttp::new()
            .with_get(&factory_meta_url("foo"), &factory_meta("foo"))
            .with_post(&maintained_instances_url("foo"), maintained_report());
        let err = refuse_pool_repo_delete_if_shipped(
            &obs_client(&http),
            "foo",
            ShippedHistoryGuardBypass::Enforce,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        let blockers = err.refusal_blockers();
        assert_eq!(blockers.len(), 2);
        assert!(
            blockers.iter().any(|b| b.contains("openSUSE:Factory")),
            "blockers: {blockers:?}"
        );
        assert!(
            blockers
                .iter()
                .any(|b| b.contains("openSUSE:Leap:15.6:Update")),
            "blockers: {blockers:?}"
        );
    }

    #[test]
    fn pool_delete_guard_override_allows_factory_and_maintained() {
        let http = FakeHttp::new()
            .with_get(&factory_meta_url("foo"), &factory_meta("foo"))
            .with_post(&maintained_instances_url("foo"), maintained_report());
        refuse_pool_repo_delete_if_shipped(
            &obs_client(&http),
            "foo",
            ShippedHistoryGuardBypass::Bypass,
        )
        .unwrap();
    }

    #[test]
    fn pool_delete_guard_factory_read_error_fails_closed_even_with_override() {
        let http = FakeHttp::new().with_get_error(&factory_meta_url("foo"), ErrorKind::ServerError);
        let err = refuse_pool_repo_delete_if_shipped(
            &obs_client(&http),
            "foo",
            ShippedHistoryGuardBypass::Bypass,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
    }

    #[test]
    fn pool_delete_guard_maintained_read_error_fails_closed() {
        let http = FakeHttp::new()
            .with_get_error(&factory_meta_url("foo"), ErrorKind::NotFound)
            .with_post_error(&maintained_instances_url("foo"), ErrorKind::ServerError);
        let err = refuse_pool_repo_delete_if_shipped(
            &obs_client(&http),
            "foo",
            ShippedHistoryGuardBypass::Enforce,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
    }

    #[test]
    fn pool_delete_guard_maintained_read_error_fails_closed_even_with_override() {
        let http = FakeHttp::new()
            .with_get_error(&factory_meta_url("foo"), ErrorKind::NotFound)
            .with_post_error(&maintained_instances_url("foo"), ErrorKind::ServerError);
        let err = refuse_pool_repo_delete_if_shipped(
            &obs_client(&http),
            "foo",
            ShippedHistoryGuardBypass::Bypass,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
    }

    #[test]
    fn pool_delete_guard_maintained_no_match_not_found_passes() {
        // The dry-run's no-match 404 is the empty list, so the
        // guard decides on "not shipped" and the delete passes.
        let http = FakeHttp::new()
            .with_get_error(&factory_meta_url("foo"), ErrorKind::NotFound)
            .with_post_error_text(
                &maintained_instances_url("foo"),
                ErrorKind::NotFound,
                &maintained_not_found_context("foo", NO_MAINTAINED_INSTANCES_DIAGNOSIS),
            );
        refuse_pool_repo_delete_if_shipped(
            &obs_client(&http),
            "foo",
            ShippedHistoryGuardBypass::Enforce,
        )
        .unwrap();
    }

    #[test]
    fn pool_delete_guard_maintained_other_not_found_fails_closed() {
        // A differently-worded 404 — a link target deleted after
        // instances were found — is a failed lookup, never empty:
        // the guard fails closed instead of letting the delete
        // proceed while the package may still be shipped.
        let http = FakeHttp::new()
            .with_get_error(&factory_meta_url("foo"), ErrorKind::NotFound)
            .with_post_error_text(
                &maintained_instances_url("foo"),
                ErrorKind::NotFound,
                &maintained_not_found_context(
                    "foo",
                    "Package not found: openSUSE:Leap:15.6:Update/foo",
                ),
            );
        let err = refuse_pool_repo_delete_if_shipped(
            &obs_client(&http),
            "foo",
            ShippedHistoryGuardBypass::Enforce,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }

    /// A real ObsClient against the loopback live instance, or None
    /// when the live env is absent (the test skips): the guard fns
    /// are pure over ObsClient, and the CLI entry point cannot run
    /// them locally (the production-base gate), so these tests are
    /// the live proof of the guard logic itself — seeded state on a
    /// real OBS, read back through the same searches the guard uses.
    struct LiveObs {
        http: &'static UreqClient,
        obs: ObsClient<'static>,
        credentials: Credentials,
        base: String,
    }

    /// The live gate, shared by the live tests and the
    /// fail-closed test: the live URL when it is set and
    /// non-empty, `None` when the test must skip. A set-but-empty
    /// URL counts as missing, like the harness — and like
    /// `live_obs`, a missing URL panics when the live workflow's
    /// marker is set instead of silently skipping: the workflow
    /// promised a live instance and the wiring broke. The
    /// fail-closed test gates on this too: it never reads the URL
    /// itself (its base is the hardcoded unreachable loopback),
    /// but it is still a live test, so the same skip-or-panic
    /// gate applies. One helper, one message: the wording names
    /// the gate that fails (the marker set, the URL missing),
    /// not a URL the calling test may not use.
    fn live_url_or_skip() -> Option<String> {
        match std::env::var("GEECTL_LIVE_URL") {
            Ok(v) if !v.trim().is_empty() => Some(v),
            _ => {
                if std::env::var_os("GEECTL_LIVE_REQUIRED").is_some() {
                    panic!(
                        "GEECTL_LIVE_REQUIRED is set but GEECTL_LIVE_URL is not set or empty: the live workflow must wire it (see .github/workflows/live.yml)"
                    );
                }
                None
            }
        }
    }

    fn live_obs() -> Option<LiveObs> {
        // Mirrors the live harness (`tests/live_obs.rs` `live_url`
        // / `validate_live_base`): a missing URL skips, unless the
        // live workflow's marker is set — then the wiring broke and
        // the test panics instead of silently skipping. A present
        // URL must be a bare loopback http:// base: these probes
        // mutate (create/delete project/package), so pointing them
        // at a real server must fail fast, not silently.
        let raw = live_url_or_skip()?;
        let base = raw.trim().trim_end_matches('/').trim().to_string();
        // The scheme is checked first: the bare-base check below
        // sees the `//` in any `scheme://` URL, so a non-http URL
        // would otherwise be reported as a bare-base violation
        // instead of a scheme violation.
        let after_scheme = base.strip_prefix("http://").unwrap_or("");
        let authority_end = after_scheme
            .find(['/', '?', '#'])
            .unwrap_or(after_scheme.len());
        if !base.starts_with("http://")
            || after_scheme[..authority_end].contains('@')
            || after_scheme.contains(['/', '?', '#'])
            || !crate::http::is_loopback_url(&base)
        {
            panic!(
                "GEECTL_LIVE_URL must be a bare loopback http:// URL (http://127.0.0.1, http://localhost, or http://[::1]); got {}",
                crate::url::sanitize_url_for_error(&base)
            );
        }
        let username =
            std::env::var("GEECTL_LIVE_OBS_USERNAME").unwrap_or_else(|_| "Admin".to_string());
        let password =
            std::env::var("GEECTL_LIVE_OBS_PASSWORD").unwrap_or_else(|_| "opensuse".to_string());
        let credentials = Credentials::Basic { username, password };
        let http: &'static UreqClient =
            Box::leak(Box::new(UreqClient::new(Timeout::default()).ok()?));
        let obs = ObsClient::with_base_and_credentials(http, &base, credentials.clone()).ok()?;
        Some(LiveObs {
            http,
            obs,
            credentials,
            base,
        })
    }

    /// A per-call counter folded into the suffix: the clock
    /// reading alone is not enough — two parallel tests can read
    /// the same nanosecond tick (the clock's granularity is
    /// coarser than a nanosecond), and the dedup guard then trips
    /// on the shared name (issue #39). The counter makes every
    /// call distinct within the process; the pid keeps it distinct
    /// across processes. Same shape as the harness
    /// (`tests/live_obs.rs` `unique_suffix`).
    static LIVE_SUFFIX_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn live_unique_suffix() -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time is after the epoch")
            .as_nanos();
        let n = LIVE_SUFFIX_COUNTER.fetch_add(1, Ordering::Relaxed);
        format!("{}-{nanos}-{n}", std::process::id())
    }

    #[test]
    fn pool_delete_guard_live_refuses_when_in_factory() {
        let Some(live) = live_obs() else {
            return;
        };
        let dry = DryRun::new(false);
        let package = format!("unhappy-pool-guard-{}", live_unique_suffix());
        // openSUSE:Factory is the guard's hardcoded project: create
        // it when absent (a previous run may already have made it —
        // the PUT updates it, so this is idempotent).
        live.obs
            .create_project(FACTORY_PROJECT, "Factory", "live guard probe", &dry)
            .expect("create openSUSE:Factory on the live instance");
        live.obs
            .create_package_with_options(
                FACTORY_PROJECT,
                &package,
                "probe",
                "probe",
                &CreatePackageOptions {
                    scmsync: None,
                    force: false,
                },
                &dry,
            )
            .expect("create the Factory package");
        let err = refuse_pool_repo_delete_if_shipped(
            &live.obs,
            &package,
            ShippedHistoryGuardBypass::Enforce,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        let blockers = err.refusal_blockers();
        assert_eq!(blockers.len(), 1);
        assert!(
            blockers[0].contains("openSUSE:Factory"),
            "blockers: {blockers:?}"
        );
        // The override allows it — and the scratch instance carries
        // no maintained products, so the maintained arm is empty.
        refuse_pool_repo_delete_if_shipped(&live.obs, &package, ShippedHistoryGuardBypass::Bypass)
            .unwrap();
        live.obs
            .delete_package(
                FACTORY_PROJECT,
                &package,
                &crate::obs::DeletePackageOptions {
                    force: false,
                    message: None,
                },
                &dry,
            )
            .expect("delete the Factory package");
        // Dropped from Factory: the guard passes.
        refuse_pool_repo_delete_if_shipped(&live.obs, &package, ShippedHistoryGuardBypass::Enforce)
            .unwrap();
    }

    #[test]
    fn scmsync_source_guard_live_refuses_factory_package_and_devel_source() {
        let Some(live) = live_obs() else {
            return;
        };
        let dry = DryRun::new(false);
        let suffix = live_unique_suffix();
        let project = format!("unhappy-pool-guard-{suffix}");
        let package = format!("unhappy-pool-guard-{suffix}");
        let repo = format!("unhappy-pool-rd7-{suffix}");
        let scmsync = format!("http://127.0.0.1:3001/pool/{repo}#main");
        let clone_url = format!("http://127.0.0.1:3001/pool/{repo}.git");
        let options = CreatePackageOptions {
            scmsync: Some(scmsync.clone()),
            force: false,
        };
        live.obs
            .create_project(&project, "probe", "live guard probe", &dry)
            .expect("create the source project");
        live.obs
            .create_package_with_options(&project, &package, "probe", "probe", &options, &dry)
            .expect("create the scmsync source package");
        live.obs
            .create_project(FACTORY_PROJECT, "Factory", "live guard probe", &dry)
            .expect("create openSUSE:Factory on the live instance");
        // The same package in Factory, tracking the same repo: the
        // Factory arm of the guard.
        live.obs
            .create_package_with_options(
                FACTORY_PROJECT,
                &package,
                "probe",
                "probe",
                &options,
                &dry,
            )
            .expect("create the Factory package");
        // A Factory package recording this package as its devel: the
        // devel arm. The meta PUT is the test's own seeding — the
        // guard only reads it.
        let devel_package = format!("unhappy-pool-guard-devel-{suffix}");
        live.obs
            .create_package_with_options(
                FACTORY_PROJECT,
                &devel_package,
                "probe",
                "probe",
                &CreatePackageOptions {
                    scmsync: None,
                    force: false,
                },
                &dry,
            )
            .expect("create the Factory devel-link package");
        let meta = format!(
            "<package name=\"{devel_package}\" project=\"{FACTORY_PROJECT}\"><title>probe</title><description>probe</description><devel project=\"{project}\" package=\"{package}\"/></package>"
        );
        let url = build_url(
            &live.base,
            &["source", FACTORY_PROJECT, &devel_package, "_meta"],
            &[],
        );
        live.http
            .put(&url, &meta, &live.credentials)
            .expect("write the devel link into the Factory package meta");
        assert_eq!(
            live.obs
                .devel_project(FACTORY_PROJECT, &devel_package)
                .expect("read the devel link back"),
            Some((project.clone(), package.clone())),
        );
        let err = refuse_delete_of_scmsync_source_repo(
            &live.obs,
            &clone_url,
            "pool",
            &repo,
            ShippedHistoryGuardBypass::Enforce,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        // Two blockers, one per arm: the Factory arm names the
        // Factory package itself (project-aware — the same-named
        // source package does not inherit it), and the devel arm
        // names the source package and the Factory package
        // recording the link. The arms are told apart by the
        // identifiers they carry, not the rendered prose.
        let blockers = err.refusal_blockers();
        assert_eq!(blockers.len(), 2, "blockers: {blockers:?}");
        let source = format!("{project}/{package}");
        let factory_package = format!("{FACTORY_PROJECT}/{package}");
        let devel_link = format!("{FACTORY_PROJECT}/{devel_package}");
        assert!(
            blockers
                .iter()
                .any(|b| b.contains(factory_package.as_str())
                    && b.contains("still in openSUSE:Factory")),
            "blockers: {blockers:?}"
        );
        assert!(
            blockers
                .iter()
                .any(|b| b.contains(source.as_str()) && b.contains(devel_link.as_str())),
            "blockers: {blockers:?}"
        );
        // Exactly one blocker names the source package: the
        // Factory arm no longer fires on it.
        assert_eq!(
            blockers
                .iter()
                .filter(|b| b.contains(source.as_str()))
                .count(),
            1,
            "blockers: {blockers:?}"
        );
        // Clear both blockers one at a time, proving each arm
        // independently: the devel link goes first — the Factory
        // arm still refuses on its own — then the Factory package,
        // and the guard passes. (The devel link goes before the
        // source package below: the devel guard refuses deleting
        // the source while the link still points at it.)
        let no_options = crate::obs::DeletePackageOptions {
            force: false,
            message: None,
        };
        live.obs
            .delete_package(FACTORY_PROJECT, &devel_package, &no_options, &dry)
            .expect("delete the Factory devel-link package");
        // The devel link is gone but the Factory package remains:
        // the Factory arm still refuses, on its own — one blocker.
        let err = refuse_delete_of_scmsync_source_repo(
            &live.obs,
            &clone_url,
            "pool",
            &repo,
            ShippedHistoryGuardBypass::Enforce,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        let blockers = err.refusal_blockers();
        assert_eq!(blockers.len(), 1);
        assert!(
            blockers[0].contains("openSUSE:Factory"),
            "blockers: {blockers:?}"
        );
        live.obs
            .delete_package(FACTORY_PROJECT, &package, &no_options, &dry)
            .expect("delete the Factory package");
        refuse_delete_of_scmsync_source_repo(
            &live.obs,
            &clone_url,
            "pool",
            &repo,
            ShippedHistoryGuardBypass::Enforce,
        )
        .unwrap();
        live.obs
            .delete_package(&project, &package, &no_options, &dry)
            .expect("delete the source package");
        let _ = live.obs.delete_project(
            &project,
            &crate::obs::DeleteProjectOptions {
                recursive: false,
                ..Default::default()
            },
            &dry,
        );
    }

    #[test]
    fn delete_guards_live_fail_closed_on_unreachable_obs() {
        // No server is needed — the point is the transport failure —
        // but the test is still live-gated, so the retry backoff
        // (1s + 2s + 4s per guard call) never slows the default suite.
        // Like the harness, a missing URL panics when the live
        // workflow's marker is set: a silent skip would hide drift.
        if live_url_or_skip().is_none() {
            return;
        }
        let credentials = Credentials::Basic {
            username: "Admin".to_string(),
            password: "opensuse".to_string(),
        };
        let http: &'static UreqClient =
            Box::leak(Box::new(UreqClient::new(Timeout::default()).unwrap()));
        let obs = ObsClient::with_base_and_credentials(http, "http://127.0.0.1:9", credentials)
            .expect("a loopback http base is valid");
        // A read failure refuses even with the override: the override
        // cannot acknowledge what cannot be read.
        let err =
            refuse_pool_repo_delete_if_shipped(&obs, "foo", ShippedHistoryGuardBypass::Bypass)
                .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NetworkError);
        let err = refuse_delete_of_scmsync_source_repo(
            &obs,
            "http://127.0.0.1:3001/pool/foo.git",
            "pool",
            "foo",
            ShippedHistoryGuardBypass::Bypass,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NetworkError);
    }

    fn scmsync_search_url(repo_url: &str) -> String {
        build_url(
            "https://api.opensuse.org",
            &["search", "package"],
            &[("match", &format!("starts-with(scmsync,'{repo_url}')"))],
        )
    }

    fn name_search_url(name: &str) -> String {
        build_url(
            "https://api.opensuse.org",
            &["search", "package"],
            &[("match", &format!("@name='{name}'"))],
        )
    }

    fn devel_package_search_url(project: &str, package: &str) -> String {
        build_url(
            "https://api.opensuse.org",
            &["search", "package"],
            &[(
                "match",
                &format!("devel/@project='{project}' and devel/@package='{package}'"),
            )],
        )
    }

    fn package_meta_url(project: &str, package: &str) -> String {
        format!("https://api.opensuse.org/source/{project}/{package}/_meta")
    }

    fn obsinfo_url(project: &str, package: &str) -> String {
        format!("https://api.opensuse.org/source/{project}/{package}/_scmsync.obsinfo")
    }

    fn scmsync_meta(project: &str, package: &str, scmsync: &str) -> String {
        format!(
            "<package name=\"{package}\" project=\"{project}\"><title>{package}</title><description>d</description><scmsync>{scmsync}</scmsync></package>"
        )
    }

    fn search_hits(hits: &[(&str, &str)]) -> String {
        let mut out = format!("<collection matches=\"{}\">", hits.len());
        for (project, package) in hits {
            out.push_str(&format!(
                "<package name=\"{package}\" project=\"{project}\"/>"
            ));
        }
        out.push_str("</collection>");
        out
    }

    fn obsinfo_body(url: &str) -> String {
        format!(
            "mtime: 1774534342\ncommit: abcdef1234567890abcdef1234567890abcdef12\nurl: {url}\nrevision: 345ba614c05cdf125665cd2733c7ba3873b9a9a9d9f46efdad002e3844e3bbf2\n"
        )
    }

    /// The scmsync-source delete guard, against a FakeHttp
    /// ObsClient: a repo whose package is in Factory, a devel
    /// source for Factory, or shipped in a maintained instance.
    const SCMSYNC_REPO_URL: &str = "https://src.opensuse.org/scarabeusiv/gitea";
    const SCMSYNC_URL: &str = "https://src.opensuse.org/scarabeusiv/gitea#main";

    fn scmsync_guard_http() -> FakeHttp {
        FakeHttp::new()
            .with_get(
                &scmsync_search_url(SCMSYNC_REPO_URL),
                &search_hits(&[("devel:tools", "gitea")]),
            )
            .with_get(&name_search_url("gitea"), &search_hits(&[]))
            .with_get(
                &package_meta_url("devel:tools", "gitea"),
                &scmsync_meta("devel:tools", "gitea", SCMSYNC_URL),
            )
    }

    fn scmsync_guard(
        http: &FakeHttp,
        bypass: ShippedHistoryGuardBypass,
    ) -> Result<(), GeectlError> {
        refuse_delete_of_scmsync_source_repo(
            &obs_client(http),
            SCMSYNC_REPO_URL,
            "scarabeusiv",
            "gitea",
            bypass,
        )
    }

    #[test]
    fn scmsync_source_guard_refuses_when_package_in_factory() {
        // The Factory package itself syncs from the repo (found
        // via the name search, verified via obsinfo): the Factory
        // arm refuses, naming the Factory package — the devel
        // candidate alongside it contributes no blocker.
        let http = scmsync_guard_http()
            .with_get(
                &name_search_url("gitea"),
                &search_hits(&[("openSUSE:Factory", "gitea")]),
            )
            .with_get(&factory_meta_url("gitea"), &factory_meta("gitea"))
            .with_get(
                &obsinfo_url("openSUSE:Factory", "gitea"),
                &obsinfo_body(SCMSYNC_REPO_URL),
            )
            .with_get(
                &devel_package_search_url("devel:tools", "gitea"),
                &search_hits(&[]),
            )
            .with_get(
                &devel_package_search_url("openSUSE:Factory", "gitea"),
                &search_hits(&[]),
            )
            .with_post(
                &maintained_instances_url("gitea"),
                "<collection></collection>",
            );
        let err = scmsync_guard(&http, ShippedHistoryGuardBypass::Enforce).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        let blockers = err.refusal_blockers();
        assert_eq!(blockers.len(), 1);
        assert!(
            blockers[0].contains("openSUSE:Factory/gitea"),
            "blockers: {blockers:?}"
        );
    }

    #[test]
    fn scmsync_source_guard_passes_when_factory_sibling_does_not_sync_from_repo() {
        // A same-named Factory package that does not sync from
        // this repo does not block: the Factory arm is
        // project-aware, so the source package does not inherit
        // its sibling's presence in Factory.
        let http = scmsync_guard_http()
            .with_get(&factory_meta_url("gitea"), &factory_meta("gitea"))
            .with_get(
                &devel_package_search_url("devel:tools", "gitea"),
                &search_hits(&[]),
            )
            .with_post(
                &maintained_instances_url("gitea"),
                "<collection></collection>",
            );
        scmsync_guard(&http, ShippedHistoryGuardBypass::Enforce).unwrap();
    }

    #[test]
    fn scmsync_source_guard_refuses_when_package_is_devel_source_for_factory() {
        let http = scmsync_guard_http()
            .with_get_error(&factory_meta_url("gitea"), ErrorKind::NotFound)
            .with_get(
                &devel_package_search_url("devel:tools", "gitea"),
                &search_hits(&[("openSUSE:Factory", "gitea")]),
            )
            .with_post(
                &maintained_instances_url("gitea"),
                "<collection></collection>",
            );
        let err = scmsync_guard(&http, ShippedHistoryGuardBypass::Enforce).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        // One blocker: the devel arm, naming the source package
        // and the Factory package recording the link.
        let blockers = err.refusal_blockers();
        assert_eq!(blockers.len(), 1);
        assert!(
            blockers[0].contains("devel:tools/gitea"),
            "blockers: {blockers:?}"
        );
        assert!(
            blockers[0].contains("openSUSE:Factory/gitea"),
            "blockers: {blockers:?}"
        );
    }

    #[test]
    fn scmsync_source_guard_refuses_when_package_shipped_in_maintained_instance() {
        let http = scmsync_guard_http()
            .with_get_error(&factory_meta_url("gitea"), ErrorKind::NotFound)
            .with_get(
                &devel_package_search_url("devel:tools", "gitea"),
                &search_hits(&[]),
            )
            .with_post(&maintained_instances_url("gitea"), maintained_report());
        let err = scmsync_guard(&http, ShippedHistoryGuardBypass::Enforce).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        let blockers = err.refusal_blockers();
        assert_eq!(blockers.len(), 1);
        assert!(
            blockers[0].contains("devel:tools/gitea"),
            "blockers: {blockers:?}"
        );
        assert!(
            blockers[0].contains("openSUSE:Leap:15.6:Update"),
            "blockers: {blockers:?}"
        );
    }

    #[test]
    fn scmsync_source_guard_names_every_blocker_for_one_package() {
        // The Factory package itself, in Factory and shipped on
        // a maintained product: one refusal names both, not just
        // the first check.
        let http = FakeHttp::new()
            .with_get(&scmsync_search_url(SCMSYNC_REPO_URL), &search_hits(&[]))
            .with_get(
                &name_search_url("gitea"),
                &search_hits(&[("openSUSE:Factory", "gitea")]),
            )
            .with_get(&factory_meta_url("gitea"), &factory_meta("gitea"))
            .with_get(
                &obsinfo_url("openSUSE:Factory", "gitea"),
                &obsinfo_body(SCMSYNC_REPO_URL),
            )
            .with_get(
                &devel_package_search_url("openSUSE:Factory", "gitea"),
                &search_hits(&[]),
            )
            .with_post(&maintained_instances_url("gitea"), maintained_report());
        let err = scmsync_guard(&http, ShippedHistoryGuardBypass::Enforce).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        let blockers = err.refusal_blockers();
        assert_eq!(blockers.len(), 2);
        assert!(
            blockers
                .iter()
                .all(|b| b.contains("openSUSE:Factory/gitea")),
            "blockers: {blockers:?}"
        );
        assert!(
            blockers.iter().any(|b| b.contains("openSUSE:Factory")),
            "blockers: {blockers:?}"
        );
        assert!(
            blockers
                .iter()
                .any(|b| b.contains("openSUSE:Leap:15.6:Update")),
            "blockers: {blockers:?}"
        );
    }

    #[test]
    fn scmsync_source_guard_names_every_blocking_package() {
        // Two packages sync from the repo: the Factory package
        // itself, and a devel source for Factory — one refusal
        // names both, not just the first.
        let http = FakeHttp::new()
            .with_get(
                &scmsync_search_url(SCMSYNC_REPO_URL),
                &search_hits(&[("devel:tools", "gitea")]),
            )
            .with_get(
                &name_search_url("gitea"),
                &search_hits(&[("openSUSE:Factory", "gitea")]),
            )
            .with_get(
                &package_meta_url("devel:tools", "gitea"),
                &scmsync_meta("devel:tools", "gitea", SCMSYNC_URL),
            )
            .with_get(&factory_meta_url("gitea"), &factory_meta("gitea"))
            .with_get(
                &obsinfo_url("openSUSE:Factory", "gitea"),
                &obsinfo_body(SCMSYNC_REPO_URL),
            )
            .with_get(
                &devel_package_search_url("devel:tools", "gitea"),
                &search_hits(&[("openSUSE:Factory", "gitea")]),
            )
            .with_get(
                &devel_package_search_url("openSUSE:Factory", "gitea"),
                &search_hits(&[]),
            )
            .with_post(
                &maintained_instances_url("gitea"),
                "<collection></collection>",
            );
        let err = scmsync_guard(&http, ShippedHistoryGuardBypass::Enforce).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        let blockers = err.refusal_blockers();
        assert_eq!(blockers.len(), 2);
        assert!(
            blockers.iter().any(|b| b.contains("devel:tools/gitea")),
            "blockers: {blockers:?}"
        );
        assert!(
            blockers
                .iter()
                .any(|b| b.contains("openSUSE:Factory/gitea")),
            "blockers: {blockers:?}"
        );
    }

    #[test]
    fn scmsync_source_guard_names_shipped_blocker_once_for_same_named_packages() {
        // Two same-named candidates, one shipment: the maintained
        // dry-run is keyed by package name, so the shipped blocker
        // is named once, on the first candidate carrying the name
        // — not once per candidate.
        let http = FakeHttp::new()
            .with_get(
                &scmsync_search_url(SCMSYNC_REPO_URL),
                &search_hits(&[("devel:tools", "gitea")]),
            )
            .with_get(
                &name_search_url("gitea"),
                &search_hits(&[("openSUSE:Factory", "gitea")]),
            )
            .with_get(
                &package_meta_url("devel:tools", "gitea"),
                &scmsync_meta("devel:tools", "gitea", SCMSYNC_URL),
            )
            .with_get(&factory_meta_url("gitea"), &factory_meta("gitea"))
            .with_get(
                &obsinfo_url("openSUSE:Factory", "gitea"),
                &obsinfo_body(SCMSYNC_REPO_URL),
            )
            .with_get(
                &devel_package_search_url("devel:tools", "gitea"),
                &search_hits(&[]),
            )
            .with_get(
                &devel_package_search_url("openSUSE:Factory", "gitea"),
                &search_hits(&[]),
            )
            .with_post(&maintained_instances_url("gitea"), maintained_report());
        let err = scmsync_guard(&http, ShippedHistoryGuardBypass::Enforce).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        let blockers = err.refusal_blockers();
        assert_eq!(blockers.len(), 2);
        assert_eq!(
            blockers
                .iter()
                .filter(|b| b.contains("still shipped on"))
                .count(),
            1,
            "blockers: {blockers:?}"
        );
        assert!(
            blockers
                .iter()
                .any(|b| b.contains("devel:tools/gitea") && b.contains("still shipped on")),
            "blockers: {blockers:?}"
        );
        assert!(
            blockers
                .iter()
                .any(|b| b.contains("openSUSE:Factory/gitea")),
            "blockers: {blockers:?}"
        );
    }

    #[test]
    fn scmsync_source_guard_passes_when_dropped_and_unmaintained() {
        // A devel consumer outside Factory does not refuse: only
        // Factory matches count.
        let http = scmsync_guard_http()
            .with_get_error(&factory_meta_url("gitea"), ErrorKind::NotFound)
            .with_get(
                &devel_package_search_url("devel:tools", "gitea"),
                &search_hits(&[("openSUSE:Backports:SLE-15-SP6", "gitea")]),
            )
            .with_post(
                &maintained_instances_url("gitea"),
                "<collection></collection>",
            );
        scmsync_guard(&http, ShippedHistoryGuardBypass::Enforce).unwrap();
    }

    #[test]
    fn scmsync_source_guard_maintained_no_match_not_found_passes() {
        // The dry-run's no-match 404 is the empty list, so the
        // guard decides on "not shipped" and the delete passes.
        let http = scmsync_guard_http()
            .with_get_error(&factory_meta_url("gitea"), ErrorKind::NotFound)
            .with_get(
                &devel_package_search_url("devel:tools", "gitea"),
                &search_hits(&[]),
            )
            .with_post_error_text(
                &maintained_instances_url("gitea"),
                ErrorKind::NotFound,
                &maintained_not_found_context("gitea", NO_MAINTAINED_INSTANCES_DIAGNOSIS),
            );
        scmsync_guard(&http, ShippedHistoryGuardBypass::Enforce).unwrap();
    }

    #[test]
    fn scmsync_source_guard_maintained_other_not_found_fails_closed() {
        // A differently-worded 404 — a link target deleted after
        // instances were found — is a failed lookup, never empty:
        // the guard fails closed instead of letting the delete
        // proceed while the package may still be shipped.
        let http = scmsync_guard_http()
            .with_get_error(&factory_meta_url("gitea"), ErrorKind::NotFound)
            .with_get(
                &devel_package_search_url("devel:tools", "gitea"),
                &search_hits(&[]),
            )
            .with_post_error_text(
                &maintained_instances_url("gitea"),
                ErrorKind::NotFound,
                &maintained_not_found_context(
                    "gitea",
                    "Package not found: openSUSE:Leap:15.6:Update/gitea",
                ),
            );
        let err = scmsync_guard(&http, ShippedHistoryGuardBypass::Enforce).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }

    #[test]
    fn scmsync_source_guard_passes_when_no_package_syncs_from_repo() {
        let http = FakeHttp::new()
            .with_get(&scmsync_search_url(SCMSYNC_REPO_URL), &search_hits(&[]))
            .with_get(&name_search_url("gitea"), &search_hits(&[]));
        scmsync_guard(&http, ShippedHistoryGuardBypass::Enforce).unwrap();
    }

    #[test]
    fn scmsync_source_guard_skips_prefix_collision_hits() {
        // The prefix search matches `gitea2` too; its own scmsync
        // names another repo, so it is skipped, and `gitea` itself
        // is dropped, not a devel source, unmaintained.
        let http = FakeHttp::new()
            .with_get(
                &scmsync_search_url(SCMSYNC_REPO_URL),
                &search_hits(&[("devel:tools", "gitea"), ("devel:tools", "gitea2")]),
            )
            .with_get(&name_search_url("gitea"), &search_hits(&[]))
            .with_get(
                &package_meta_url("devel:tools", "gitea"),
                &scmsync_meta("devel:tools", "gitea", SCMSYNC_URL),
            )
            .with_get(
                &package_meta_url("devel:tools", "gitea2"),
                &scmsync_meta(
                    "devel:tools",
                    "gitea2",
                    "https://src.opensuse.org/scarabeusiv/gitea2#main",
                ),
            )
            .with_get_error(&factory_meta_url("gitea"), ErrorKind::NotFound)
            .with_get(
                &devel_package_search_url("devel:tools", "gitea"),
                &search_hits(&[]),
            )
            .with_post(
                &maintained_instances_url("gitea"),
                "<collection></collection>",
            );
        scmsync_guard(&http, ShippedHistoryGuardBypass::Enforce).unwrap();
    }

    #[test]
    fn scmsync_source_guard_finds_factory_package_via_obsinfo() {
        // The name arm finds the Factory package, whose meta
        // carries no `<scmsync>`; the obsinfo fallback verifies
        // it, and the Factory check then refuses.
        let http = FakeHttp::new()
            .with_get(&scmsync_search_url(SCMSYNC_REPO_URL), &search_hits(&[]))
            .with_get(
                &name_search_url("gitea"),
                &search_hits(&[("openSUSE:Factory", "gitea")]),
            )
            .with_get(&factory_meta_url("gitea"), &factory_meta("gitea"))
            .with_get(
                &obsinfo_url("openSUSE:Factory", "gitea"),
                &obsinfo_body(SCMSYNC_REPO_URL),
            )
            .with_get(
                &devel_package_search_url("openSUSE:Factory", "gitea"),
                &search_hits(&[]),
            )
            .with_post(
                &maintained_instances_url("gitea"),
                "<collection></collection>",
            );
        let err = scmsync_guard(&http, ShippedHistoryGuardBypass::Enforce).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        let blockers = err.refusal_blockers();
        assert_eq!(blockers.len(), 1);
        assert!(
            blockers[0].contains("openSUSE:Factory/gitea"),
            "blockers: {blockers:?}"
        );
    }

    #[test]
    fn scmsync_source_guard_override_allows_in_factory_package() {
        // The override allows the refusal, but the reads still
        // run: the devel search and the maintained read are
        // stubbed too.
        let http = scmsync_guard_http()
            .with_get(&factory_meta_url("gitea"), &factory_meta("gitea"))
            .with_get(
                &devel_package_search_url("devel:tools", "gitea"),
                &search_hits(&[]),
            )
            .with_post(
                &maintained_instances_url("gitea"),
                "<collection></collection>",
            );
        scmsync_guard(&http, ShippedHistoryGuardBypass::Bypass).unwrap();
    }

    #[test]
    fn scmsync_source_guard_factory_read_error_fails_closed_even_with_override() {
        // The Factory package syncs from the repo, so resolving
        // it reads its meta — and that read fails: the guard fails
        // closed even with the override.
        let http = scmsync_guard_http()
            .with_get(
                &name_search_url("gitea"),
                &search_hits(&[("openSUSE:Factory", "gitea")]),
            )
            .with_get_error(&factory_meta_url("gitea"), ErrorKind::ServerError);
        let err = scmsync_guard(&http, ShippedHistoryGuardBypass::Bypass).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
    }

    #[test]
    fn scmsync_source_guard_refuses_pool_repo_with_factory_package() {
        // The pool case, through the scmsync arm: a package synced
        // from pool/systemd that is still in Factory refuses with
        // the same semantics as the pool guard. The Factory
        // package itself syncs from the pool repo (found via the
        // name search, verified via obsinfo); the Leap candidate
        // alongside it does not inherit its blocker.
        let pool_url = "https://src.opensuse.org/pool/systemd";
        let http = FakeHttp::new()
            .with_get(
                &scmsync_search_url(pool_url),
                &search_hits(&[("openSUSE:Leap:15.6:Update", "systemd")]),
            )
            .with_get(
                &name_search_url("systemd"),
                &search_hits(&[("openSUSE:Factory", "systemd")]),
            )
            .with_get(
                &package_meta_url("openSUSE:Leap:15.6:Update", "systemd"),
                &scmsync_meta(
                    "openSUSE:Leap:15.6:Update",
                    "systemd",
                    "https://src.opensuse.org/pool/systemd#slfo-1.2",
                ),
            )
            .with_get(&factory_meta_url("systemd"), &factory_meta("systemd"))
            .with_get(
                &obsinfo_url("openSUSE:Factory", "systemd"),
                &obsinfo_body(pool_url),
            )
            .with_get(
                &devel_package_search_url("openSUSE:Leap:15.6:Update", "systemd"),
                &search_hits(&[]),
            )
            .with_get(
                &devel_package_search_url("openSUSE:Factory", "systemd"),
                &search_hits(&[]),
            )
            .with_post(
                &maintained_instances_url("systemd"),
                "<collection></collection>",
            );
        let err = refuse_delete_of_scmsync_source_repo(
            &obs_client(&http),
            pool_url,
            "pool",
            "systemd",
            ShippedHistoryGuardBypass::Enforce,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        let blockers = err.refusal_blockers();
        assert_eq!(blockers.len(), 1);
        assert!(
            blockers[0].contains("openSUSE:Factory/systemd"),
            "blockers: {blockers:?}"
        );
    }

    #[test]
    fn production_gitea_base_matches_the_canonical_url() {
        assert!(is_production_gitea_base("https://src.opensuse.org"));
    }

    #[test]
    fn production_gitea_base_matches_case_and_default_port_variants() {
        assert!(is_production_gitea_base("https://SRC.OPENSUSE.ORG"));
        assert!(is_production_gitea_base("https://src.opensuse.org:443"));
        assert!(is_production_gitea_base("https://src.opensuse.org/"));
        assert!(is_production_gitea_base("https://user@src.opensuse.org"));
    }

    #[test]
    fn production_gitea_base_rejects_other_hosts_and_ports() {
        assert!(!is_production_gitea_base("https://src.opensuse.org:8443"));
        assert!(!is_production_gitea_base("https://src.opensuse.org:80"));
        assert!(!is_production_gitea_base("http://127.0.0.1:3001"));
        assert!(!is_production_gitea_base("https://example.org"));
    }

    #[test]
    fn render_commit_statuses_renders_a_table() {
        let text = render_commit_statuses(&[sample_status()]);
        assert_eq!(
            text,
            "CONTEXT STATE   DESCRIPTION     TARGET\nobs     success Build succeeded https://ci.example.org/1"
        );
    }

    #[test]
    fn render_commit_statuses_flattens_newlines_and_strips_controls() {
        // A status description carrying a newline (server-authored
        // free text) would break the table rows; the render keeps
        // one line per status, and escape sequences strip the same
        // way as the other tables — leaving a marker where
        // characters were removed.
        let mut status = sample_status();
        status.description = "Build\nsucceeded".to_string();
        status.context = "ob\u{1b}[2Js".to_string();
        let text = render_commit_statuses(&[status]);
        assert_eq!(
            text,
            "CONTEXT STATE   DESCRIPTION     TARGET\nob…[2Js success Build succeeded https://ci.example.org/1"
        );
    }

    #[test]
    fn render_commit_statuses_marks_stripped_terminal_controls() {
        // The context and description are server free text and reach
        // the terminal through the table: escape sequences, bells,
        // and bidirectional marks are stripped, leaving a marker
        // where characters were removed.
        let mut status = sample_status();
        status.context = "o\u{202e}bs".to_string();
        status.description = "bu\u{1b}[2Jild\u{7} ok".to_string();
        let text = render_commit_statuses(&[status]);
        assert!(!text.contains('\u{1b}'), "text: {text}");
        assert!(!text.contains('\u{7}'), "text: {text}");
        assert!(!text.contains('\u{202e}'), "text: {text}");
        assert!(text.contains("o…bs"), "text: {text}");
        assert!(text.contains("bu…[2Jild… ok"), "text: {text}");
    }

    #[test]
    fn render_commit_statuses_empty_is_no_statuses() {
        assert_eq!(render_commit_statuses(&[]), "no statuses");
    }

    #[test]
    fn render_whoami_shows_only_the_present_fields() {
        let user = GiteaUser {
            login: "scarabeus_iv".to_string(),
            full_name: "Tomáš Chvátal".to_string(),
            email: "tomas.chvatal@gmail.com".to_string(),
        };
        assert_eq!(
            render_whoami(&user),
            "login: scarabeus_iv\nfull_name: Tomáš Chvátal\nemail: tomas.chvatal@gmail.com"
        );
        let user = GiteaUser {
            login: "scarabeus_iv".to_string(),
            full_name: String::new(),
            email: String::new(),
        };
        assert_eq!(render_whoami(&user), "login: scarabeus_iv");
    }

    #[test]
    fn render_whoami_flattens_newlines() {
        let user = GiteaUser {
            login: "scarabeus_iv\nemail: forged@example.com".to_string(),
            full_name: "Tomáš\nChvátal".to_string(),
            email: "tomas.chvatal@gmail.com\nlogin: forged".to_string(),
        };
        assert_eq!(
            render_whoami(&user),
            "login: scarabeus_iv email: forged@example.com\nfull_name: Tomáš Chvátal\nemail: tomas.chvatal@gmail.com login: forged"
        );
    }

    #[test]
    fn gitea_commands_parse() {
        assert!(matches!(
            parse(&["geectl", "gitea", "repo-get", "pool", "systemd"]),
            GiteaCommand::RepoGet { .. }
        ));
        let parsed = parse(&[
            "geectl",
            "gitea",
            "repo-list",
            "--owner",
            "alice",
            "--org",
            "pool",
        ]);
        assert!(matches!(
            parsed,
            GiteaCommand::RepoList(RepoListArgs {
                owner: Some(owner),
                org: Some(org),
            }) if owner == "alice" && org == "pool"
        ));
        assert!(matches!(
            parse(&["geectl", "gitea", "repo-search", "geectl"]),
            GiteaCommand::RepoSearch { query } if query == "geectl"
        ));
        assert!(matches!(
            parse(&["geectl", "gitea", "whoami"]),
            GiteaCommand::Whoami
        ));
        assert!(matches!(
            parse(&["geectl", "gitea", "whois"]),
            GiteaCommand::Whoami
        ));
        let parsed = parse(&[
            "geectl",
            "gitea",
            "repo-create",
            "vim",
            "--private",
            "--description",
            "Vim, the editor",
            "--default-branch",
            "factory",
            "--org",
            "pool",
        ]);
        assert!(matches!(
            parsed,
            GiteaCommand::RepoCreate(RepoCreateArgs {
                private: true,
                description: Some(description),
                default_branch: Some(branch),
                org: Some(org),
                ..
            }) if description == "Vim, the editor" && branch == "factory" && org == "pool"
        ));
        assert!(matches!(
            parse(&["geectl", "gitea", "repo-delete", "pool", "vim", "--force"]),
            GiteaCommand::RepoDelete { force: true, .. }
        ));
        let parsed = parse(&[
            "geectl",
            "gitea",
            "repo-fork",
            "pool",
            "systemd",
            "--new-name",
            "systemd-fork",
            "--organization",
            "pool",
        ]);
        assert!(matches!(
            parsed,
            GiteaCommand::RepoFork(RepoForkArgs {
                new_name: Some(name),
                organization: Some(org),
                ..
            }) if name == "systemd-fork" && org == "pool"
        ));
        assert!(matches!(
            parse(&["geectl", "gitea", "branch-list", "pool", "systemd"]),
            GiteaCommand::BranchList { .. }
        ));
        assert!(matches!(
            parse(&[
                "geectl",
                "gitea",
                "branch-get",
                "pool",
                "systemd",
                "factory"
            ]),
            GiteaCommand::BranchGet { .. }
        ));
        assert!(matches!(
            parse(&[
                "geectl",
                "gitea",
                "branch-head",
                "pool",
                "systemd",
                "factory"
            ]),
            GiteaCommand::BranchHead { .. }
        ));
        assert!(matches!(
            parse(&[
                "geectl",
                "gitea",
                "branch-create",
                "pool",
                "systemd",
                "slfo-1.2"
            ]),
            GiteaCommand::BranchCreate { .. }
        ));
        assert!(matches!(
            parse(&[
                "geectl",
                "gitea",
                "branch-create",
                "pool",
                "systemd",
                "slfo-1.2",
                "--from",
                "main"
            ]),
            GiteaCommand::BranchCreate { .. }
        ));
        let parsed = parse(&[
            "geectl", "gitea", "raw-file", "pool", "systemd", ".obs", "--ref", "factory",
        ]);
        assert!(matches!(
            parsed,
            GiteaCommand::RawFile {
                git_ref: Some(git_ref),
                ..
            } if git_ref == "factory"
        ));
        assert!(matches!(
            parse(&["geectl", "gitea", "raw-file", "pool", "systemd", ".obs"]),
            GiteaCommand::RawFile { git_ref: None, .. }
        ));
        assert!(matches!(
            parse(&[
                "geectl",
                "gitea",
                "commit-statuses",
                "pool",
                "systemd",
                "0123456789abcdef0123456789abcdef01234567"
            ]),
            GiteaCommand::CommitStatuses { .. }
        ));
        let parsed = parse(&[
            "geectl",
            "gitea",
            "repo-tree",
            "openSUSE",
            "Leap",
            "4681fa1363c6d1a2218eab370c698ad4532efb14455e149f48d7882f95dc4c68",
            "--recursive",
        ]);
        assert!(matches!(
            parsed,
            GiteaCommand::RepoTree {
                recursive: true,
                ..
            }
        ));
        assert!(matches!(
            parse(&[
                "geectl",
                "gitea",
                "repo-tree",
                "openSUSE",
                "Leap",
                "4681fa1363c6d1a2218eab370c698ad4532efb14455e149f48d7882f95dc4c68",
            ]),
            GiteaCommand::RepoTree {
                recursive: false,
                ..
            }
        ));
    }

    /// The `openSUSE/Leap` tree fixture: the real top level at the
    /// `leap-16.1` head, as the library test cans it.
    fn tree_fixture() -> GiteaTree {
        GiteaTree {
            sha: "d0c6c7f90b3073d4768ae8eebb4fb2431e467c4173b0540ff17b29443bede98d".to_string(),
            entries: vec![
                GiteaTreeEntry {
                    path: ".gitea".to_string(),
                    mode: "040000".to_string(),
                    entry_type: "tree".to_string(),
                    size: Some(0),
                    sha: "d9d88efa9ba08b057d39be1afbb3a08e1f0d448fc2ea79c000cd8f1e8a972afd"
                        .to_string(),
                },
                GiteaTreeEntry {
                    path: ".gitattributes".to_string(),
                    mode: "100644".to_string(),
                    entry_type: "blob".to_string(),
                    size: Some(869),
                    sha: "d876a93587c1a9fc506eddd4139b8ed2cf73bd11718aae8a7c67e243144a01b0"
                        .to_string(),
                },
            ],
            truncated: false,
        }
    }

    #[test]
    fn repo_tree_payload_carries_tree_sha_and_entries() {
        let tree = tree_fixture();
        let payload = json!({
            "owner": "openSUSE",
            "repo": "Leap",
            "sha": "4681fa1363c6d1a2218eab370c698ad4532efb14455e149f48d7882f95dc4c68",
            "tree_sha": tree.sha,
            "truncated": tree.truncated,
            "recursive": true,
            "entries": tree
                .entries
                .iter()
                .map(gitea_tree_entry_json)
                .collect::<Vec<_>>(),
        });
        assert_eq!(
            payload["tree_sha"],
            "d0c6c7f90b3073d4768ae8eebb4fb2431e467c4173b0540ff17b29443bede98d"
        );
        assert_eq!(payload["truncated"], false);
        assert_eq!(payload["entries"][0]["type"], "tree");
        assert_eq!(payload["entries"][0]["size"], 0);
        assert_eq!(payload["entries"][1]["path"], ".gitattributes");
        assert_eq!(payload["entries"][1]["size"], 869);
    }

    #[test]
    fn repo_tree_text_is_tree_sha_and_table() {
        let tree = tree_fixture();
        let text = with_header("owner: openSUSE repo: Leap", render_tree(&tree));
        assert_eq!(
            text,
            "owner: openSUSE repo: Leap\ntree: d0c6c7f90b3073d4768ae8eebb4fb2431e467c4173b0540ff17b29443bede98d\nPATH           MODE   TYPE SIZE SHA\n.gitea         040000 tree 0    d9d88efa9ba08b057d39be1afbb3a08e1f0d448fc2ea79c000cd8f1e8a972afd\n.gitattributes 100644 blob 869  d876a93587c1a9fc506eddd4139b8ed2cf73bd11718aae8a7c67e243144a01b0"
        );
    }

    #[test]
    fn repo_tree_text_marks_a_truncated_listing() {
        let mut tree = tree_fixture();
        tree.truncated = true;
        let text = render_tree(&tree);
        assert!(text.contains("truncated: yes"));
        assert!(
            text.contains("tree: d0c6c7f90b3073d4768ae8eebb4fb2431e467c4173b0540ff17b29443bede98d")
        );
    }

    #[test]
    fn repo_tree_text_of_an_empty_tree() {
        let tree = GiteaTree {
            sha: "d0c6c7f90b3073d4768ae8eebb4fb2431e467c4173b0540ff17b29443bede98d".to_string(),
            entries: vec![],
            truncated: false,
        };
        assert_eq!(
            render_tree(&tree),
            "tree: d0c6c7f90b3073d4768ae8eebb4fb2431e467c4173b0540ff17b29443bede98d\nno entries"
        );
    }

    #[test]
    fn repo_tree_render_strips_control_characters() {
        let tree = GiteaTree {
            sha: "d0c6c7f90b3073d4768ae8eebb4fb2431e467c4173b0540ff17b29443bede98d".to_string(),
            entries: vec![GiteaTreeEntry {
                path: "a\x1b[31mred\nx".to_string(),
                mode: "10\n0\x1b[644".to_string(),
                entry_type: "bl\x1b[31mob\n".to_string(),
                size: Some(1),
                sha: "d876a935\x1b[31m87c1a9fc506eddd4139b8ed2cf73bd11718aae8a7c67e243144a0\n1b0"
                    .to_string(),
            }],
            truncated: false,
        };
        let text = render_tree(&tree);
        assert!(!text.chars().any(|c| c.is_control() && c != '\n'));
        assert!(text.contains("a\u{2026}[31mred x"));
        assert!(text.contains("10 0\u{2026}[644"));
        assert!(text.contains("bl\u{2026}[31mob "));
        // The newline inside the SHA flattens to a space mid-cell.
        assert!(text.contains(
            "d876a935\u{2026}[31m87c1a9fc506eddd4139b8ed2cf73bd11718aae8a7c67e243144a0 1b0"
        ));
    }

    #[test]
    fn unknown_gitea_command_fails_to_parse() {
        assert!(Cli::try_parse_from(["geectl", "gitea", "frobnicate"]).is_err());
        assert!(Cli::try_parse_from(["geectl", "gitea", "repo-get", "only-one"]).is_err());
    }

    #[test]
    fn cleanup_forks_parses() {
        assert!(matches!(
            parse(&["geectl", "gitea", "cleanup-forks"]),
            GiteaCommand::CleanupForks { user: None }
        ));
        assert!(matches!(
            parse(&["geectl", "gitea", "cleanup-forks", "--user", "fbui"]),
            GiteaCommand::CleanupForks {
                user: Some(user)
            } if user == "fbui"
        ));
    }

    #[test]
    fn cleanup_fork_entry_json_carries_the_shared_project_fork_reason() {
        // The project-fork skip reason lives in one place
        // (obs/request.rs): the accept-path skip and the
        // cleanup-forks payload read the same string.
        let entry = CleanupForkEntry {
            project: "home:scarabeus_iv:branches:games".to_string(),
            package: Some("_project".to_string()),
            outcome: CleanupForkOutcome::ProjectFork {
                fork: "fbui/_ObsPrj#master".to_string(),
                fork_obsolete: true,
            },
        };
        let payload = cleanup_fork_entry_json(&entry);
        assert_eq!(payload["outcome"].as_str(), Some("project_fork"));
        assert_eq!(
            payload["reason"].as_str(),
            Some(PROJECT_FORK_NO_HOME_PACKAGE_REASON)
        );
    }

    fn sample_repository() -> GiteaRepository {
        GiteaRepository {
            owner: GiteaOwner {
                login: "pool".to_string(),
            },
            name: "systemd".to_string(),
            full_name: "pool/systemd".to_string(),
            parent: None,
            default_branch: "factory".to_string(),
            private: false,
            description: None,
            website: None,
            clone_url: "https://src.opensuse.org/pool/systemd.git".to_string(),
            ssh_url: "git@src.opensuse.org:pool/systemd.git".to_string(),
            permissions: None,
        }
    }

    fn sample_fork() -> GiteaRepository {
        let mut fork = sample_repository();
        fork.owner = GiteaOwner {
            login: "alice".to_string(),
        };
        fork.name = "systemd".to_string();
        fork.full_name = "alice/systemd".to_string();
        fork.parent = Some(GiteaParent {
            owner: GiteaOwner {
                login: "pool".to_string(),
            },
            name: "systemd".to_string(),
            full_name: "pool/systemd".to_string(),
        });
        fork
    }

    fn sample_branch() -> GiteaBranch {
        GiteaBranch {
            name: "factory".to_string(),
            commit: GiteaBranchCommit {
                id: "0123456789abcdef0123456789abcdef01234567".to_string(),
                message: "Update systemd".to_string(),
            },
            protected: true,
        }
    }

    #[test]
    fn repo_list_header_echoes_the_filters() {
        assert_eq!(
            repo_list_header(&RepoListArgs {
                owner: None,
                org: None,
            }),
            "owner: own"
        );
        assert_eq!(
            repo_list_header(&RepoListArgs {
                owner: Some("alice".to_string()),
                org: None,
            }),
            "owner: alice"
        );
        assert_eq!(
            repo_list_header(&RepoListArgs {
                owner: None,
                org: Some("pool".to_string()),
            }),
            "org: pool"
        );
        assert_eq!(
            repo_list_header(&RepoListArgs {
                owner: Some("alice".to_string()),
                org: Some("pool".to_string()),
            }),
            "owner: alice org: pool"
        );
    }

    #[test]
    fn repository_renders_parent_when_a_fork() {
        let text = render_repository(&sample_fork());
        assert!(text.starts_with("repo: alice/systemd"));
        assert!(text.contains("parent: pool/systemd"));
        assert!(text.contains("default branch: factory"));
        assert!(text.contains("private: no"));
        assert!(text.contains("clone: https://src.opensuse.org/pool/systemd.git"));
        let payload = gitea_repository_json(&sample_fork());
        assert_eq!(payload["parent"]["full_name"], "pool/systemd");
        assert_eq!(payload["parent"]["owner"]["login"], "pool");
        assert_eq!(payload["private"], false);
        let plain = render_repository(&sample_repository());
        assert!(!plain.contains("parent:"));
    }

    #[test]
    fn repositories_render_a_table_without_clone_urls() {
        let text = render_repositories(&[sample_repository(), sample_fork()]);
        assert!(text.contains("pool/systemd"));
        assert!(text.contains("alice/systemd"));
        assert!(!text.contains("src.opensuse.org"));
        assert_eq!(render_repositories(&[]), "no repositories");
        // The fork parent is JSON-only: a fork-only list carries the
        // fork's own name and the PRIVATE column, never the parent.
        let fork_only = render_repositories(&[sample_fork()]);
        assert!(fork_only.contains("alice/systemd"));
        assert!(!fork_only.contains("pool/systemd"));
        assert!(fork_only.contains("PRIVATE"));
        let row = fork_only
            .lines()
            .find(|line| line.contains("alice/systemd"))
            .expect("fork row present");
        assert!(row.ends_with("no"), "{row}");
    }

    #[test]
    fn repo_search_text_carries_the_query_header() {
        assert_eq!(repo_search_header("geectl"), "query: \"geectl\"");
        let text = with_header(
            &repo_search_header("geectl"),
            render_repositories(&[sample_repository(), sample_fork()]),
        );
        assert!(text.starts_with("query: \"geectl\"\n"));
        assert!(text.contains("pool/systemd"));
        assert!(text.contains("alice/systemd"));
        let empty = with_header(&repo_search_header("nobody"), render_repositories(&[]));
        assert_eq!(empty, "query: \"nobody\"\nno repositories");
        // A newline in the query cannot forge a second header line:
        // the header stays one line with the escape visible.
        let forged = repo_search_header("a\nb");
        assert_eq!(forged, "query: \"a\\nb\"");
        assert_eq!(forged.lines().count(), 1);
    }

    #[test]
    fn branch_renders_head_and_protection() {
        let text = render_branch(&sample_branch());
        assert!(text.starts_with("branch: factory"));
        assert!(text.contains("commit: 0123456789abcdef0123456789abcdef01234567"));
        assert!(text.contains("message: Update systemd"));
        assert!(text.contains("protected: yes"));
        let payload = gitea_branch_json(&sample_branch());
        assert_eq!(
            payload["commit"]["id"],
            "0123456789abcdef0123456789abcdef01234567"
        );
        assert_eq!(payload["protected"], true);
        assert_eq!(render_branches(&[]), "no branches");
    }

    #[test]
    fn mutation_result_carries_dry_run_and_plan_in_order() {
        let payload = json!({ "owner": "pool", "repo": "systemd" });
        let (payload, text) = mutation_result(
            payload,
            "owner: pool repo: systemd".to_string(),
            "dry-run: would delete repository pool/systemd".to_string(),
            true,
            Some(vec!["delete repository pool/systemd".to_string()]),
        );
        assert_eq!(payload["dry_run"], true);
        assert_eq!(payload["plan"][0], "delete repository pool/systemd");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "owner: pool repo: systemd");
        assert_eq!(lines[1], "dry_run: true");
        assert!(lines[2].starts_with("dry-run: would delete"));
        assert_eq!(lines[3], "delete repository pool/systemd");
    }

    #[test]
    fn repo_create_result_line_carries_privacy_and_default_branch() {
        let fork = sample_fork();
        assert_eq!(
            repo_create_result_line(Some(&fork), "systemd", false, &None, &None),
            "created repository alice/systemd"
        );
        assert_eq!(
            repo_create_result_line(
                Some(&fork),
                "systemd",
                true,
                &Some("factory".to_string()),
                &None
            ),
            "created repository alice/systemd (private, default branch factory)"
        );
        assert_eq!(
            repo_create_result_line(None, "systemd", false, &None, &None),
            "dry-run: would create repository systemd"
        );
        assert_eq!(
            repo_create_result_line(None, "systemd", true, &Some("main".to_string()), &None),
            "dry-run: would create repository systemd (private, default branch main)"
        );
    }

    #[test]
    fn repo_create_result_line_names_the_org_in_dry_run() {
        // Live, the full name already carries the org; in
        // dry-run the org has to be named explicitly, or the
        // plan would read as a personal-account create.
        assert_eq!(
            repo_create_result_line(None, "systemd", false, &None, &Some("pool".to_string())),
            "dry-run: would create repository pool/systemd"
        );
        assert_eq!(
            repo_create_result_line(
                None,
                "systemd",
                true,
                &Some("main".to_string()),
                &Some("pool".to_string())
            ),
            "dry-run: would create repository pool/systemd (private, default branch main)"
        );
    }

    #[test]
    fn repo_fork_result_line_carries_the_fork_target() {
        let fork = sample_fork();
        assert_eq!(
            repo_fork_result_line(Some(&fork), "pool", "systemd"),
            "forked repository pool/systemd to alice/systemd"
        );
        assert_eq!(
            repo_fork_result_line(None, "pool", "systemd"),
            "dry-run: would fork repository pool/systemd"
        );
    }

    /// The agreement test: every id, name, and revision the JSON
    /// payload carries appears in the text rendering, except the
    /// documented omissions (clone URLs in `repo-list`, commit
    /// messages in `branch-list`).
    #[test]
    fn text_carries_every_identifying_field() {
        let repo = sample_fork();
        let text = render_repository(&repo);
        for field in [
            "alice/systemd",
            "pool/systemd",
            "factory",
            "https://src.opensuse.org/pool/systemd.git",
            "git@src.opensuse.org:pool/systemd.git",
        ] {
            assert!(text.contains(field), "repo text misses {field}:\n{text}");
        }
        let text = render_repositories(&[sample_repository(), sample_fork()]);
        for field in ["pool/systemd", "alice/systemd", "factory"] {
            assert!(
                text.contains(field),
                "repo list text misses {field}:\n{text}"
            );
        }
        assert!(!text.contains("src.opensuse.org"));

        let branch = sample_branch();
        let text = render_branches(std::slice::from_ref(&branch));
        assert!(text.contains("factory"));
        assert!(text.contains("0123456789abcdef0123456789abcdef01234567"));
        assert!(text.contains("yes"));
        assert!(!text.contains("Update systemd"));
        let text = render_branch(&branch);
        for field in [
            "factory",
            "0123456789abcdef0123456789abcdef01234567",
            "Update systemd",
            "protected: yes",
        ] {
            assert!(text.contains(field), "branch text misses {field}:\n{text}");
        }
    }

    #[test]
    fn build_comment_json_and_text_agree() {
        let reference = PullRequestRef::Gitea {
            owner: "openSUSE".to_string(),
            repo: "geectl".to_string(),
            number: 122,
        };
        let comment = Some(ReviewComment {
            id: 7,
            author: "plusky".to_string(),
            created: "2026-11-22T19:52:58Z".to_string(),
            body: "One nit.".to_string(),
            parent_id: None,
            diff_target: None,
            diff_file: None,
            diff_line: None,
        });
        let link = "https://build.opensuse.org/package/show/home:test/foo";
        let body = "Build results for home:test/foo: https://build.opensuse.org/package/show/home:test/foo";
        let dry_run = DryRun::new(false);
        let payload =
            build_comment_payload(&reference, "home:test", "foo", link, &comment, &dry_run)
                .unwrap();
        assert_eq!(payload["reference"], "gitea:openSUSE/geectl#122");
        assert_eq!(payload["project"], "home:test");
        assert_eq!(payload["package"], "foo");
        assert_eq!(payload["link"], link);
        assert_eq!(payload["comment"]["id"], 7);
        assert_eq!(payload["comment"]["author"], "plusky");
        assert_eq!(payload["comment"]["body"], "One nit.");
        assert_eq!(payload["dry_run"], false);

        let text = build_comment_text(&reference, "home:test", "foo", &comment, body, &dry_run);
        for expected in [
            "gitea:openSUSE/geectl#122",
            "comment 7",
            "plusky",
            "Build results for home:test/foo",
        ] {
            assert!(
                text.contains(expected),
                "text missing {expected:?}:\n{text}"
            );
        }

        let dry_run = DryRun::new(true);
        dry_run.allow("comment on pull request openSUSE/geectl#122");
        let payload =
            build_comment_payload(&reference, "home:test", "foo", link, &None, &dry_run).unwrap();
        assert_eq!(payload["comment"], Value::Null);
        assert_eq!(payload["dry_run"], true);
        assert_eq!(
            payload["plan"][0],
            "[dry-run] would: comment on pull request openSUSE/geectl#122"
        );

        let text = build_comment_text(&reference, "home:test", "foo", &None, body, &dry_run);
        assert!(
            text.starts_with(
                "dry-run: would post the build-link comment on gitea:openSUSE/geectl#122 for home:test/foo:"
            ),
            "text: {text}"
        );
        assert!(text.contains(body), "text: {text}");
    }
}
