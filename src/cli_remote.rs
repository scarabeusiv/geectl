//! Remote CLI commands (`geectl remote ...`).
//!
//! The inspection surface for what the distribution holds: file
//! contents and downloads, listings, history, meta, search, ownership,
//! per-product versions, and diffs — plus the group's mutations, which edit a project's repository
//! list in its meta (`repo-add`, `repo-remove`), create, upload
//! to, delete, restore, aggregate, release, lock, unlock, and
//! add channels and containers to projects and packages, or
//! create an operation-scoped trigger token
//! (`create-token`). Each command is a thin wrapper over one `ObsClient`
//! operation: the flags mirror the library parameters, the JSON
//! payload carries the typed values, and the text renderer prints
//! the same values in a human-readable form. No XML reaches the user
//! anywhere.
//!
//! The command surface follows osc's read commands where they exist
//! (`cat`, `ls`, `log`, `meta`, `search`, `maintainer`, `whois`,
//! `develproject`), with the deliberate deviations listed in the CLI
//! swaps table (see `docs/cli-swaps.md`): one
//! command per library operation instead of osc's overloaded commands,
//! explicit project/package arguments everywhere (no working-copy
//! context) — except `devel-project`, whose target project is an
//! option (`--target-project`, default Factory) rather than a
//! positional — and one flag name per concept.
//!
//! Two diffs differ from osc by mechanism, not just by name. osc
//! `rdiff` is a server-side diff; geectl's `revision-patch` and
//! `project-diff` are computed client-side from per-file reads (the
//! library lists and cats the files itself), so a large `project-diff`
//! issues many requests and a differing binary file fails the call.
//! And osc `rdiff`'s two-package form has no counterpart here at all:
//! the library has no public two-package diff op (see issue #74).
//!
//! Coordinate header (design rule 1):
//! every text rendering opens with one header line echoing the query
//! coordinates — the required positionals, in the order project,
//! package (`project: p package: k`), or the command's own coordinate
//! where the query has no project (`term:`, `login:`, `binary:`).
//! Tables stay as designed; the header is the only addition. Two
//! commands are content commands and stay verbatim (design rule 4):
//! `cat` (the file itself) and the diffs (`revision-patch`,
//! `project-diff`, `diff-packages`) — a synthetic empty line (`no changes …`,
//! `no packages`) still carries the header. Three single-object
//! renders need no separate header because their first line already
//! is the coordinate: `project-meta` (`name:`), `package-meta`
//! (`name:` + `project:`) and `whois` (`login:`). `list-projects`
//! carries no header either: the query names no project, package,
//! or term to echo, so the table is the whole rendering.
//! `list-staging-projects` echoes the workflow project (`project:`);
//! `staging-project` echoes the workflow project and the staging
//! name (`project:` + `staging:`). `search-projects-by-person`
//! echoes the login (`login:`); `count-scmsync-projects` echoes the
//! URL prefix (`url-prefix:`). `create-token` echoes the operation
//! (`operation:`), plus the project and package when the token is
//! scoped (`project:` + `package:`). `versions` echoes the package
//! (`package:`).
//!
//! The group's mutations follow the
//! CLI-wide rule: dry-run by default, the global `--live` performs
//! them, and the text opens with the coordinate header, then
//! `dry_run:`, then the result line and the plan.
//!
//! Documented omissions (not gaps): `list-files` text
//! carries no md5 (a verification value, not an identifier);
//! `package-log` text carries no comment or srcmd5 (long free text
//! and a verification value); search tables carry no description
//! (long free text — titles stay); `revision-patch`,
//! `project-diff`, and `diff-packages` diffs are the server text
//! itself, not re-rendered. `create-project` and `create-package`
//! text carries no description (long free text); `create-token`
//! text carries no description either (free text — the dry-run plan
//! names it); `delete-project`
//! text carries no comment (a message, not an identifier);
//! `delete-package` text carries no message (long free text — the
//! dry-run plan names a truncated message); `create-package` text
//! carries no `force` (a boolean; the dry-run plan names it when
//! set). `lock` and `unlock` text carry no message either (a
//! message, not an identifier — the dry-run plan names a
//! truncated message).
//! The JSON payload remains the complete record in every case.

use crate::auth::{
    alias_for_url, gitea_alias_vars, read_secret_file_production, resolve_scm_token, snapshot_env,
    Credentials, EnvGiteaAuth, EnvObsAuth, FileReader, VarLookup, GITEA_TOKEN_FILE_VAR,
    GITEA_TOKEN_VAR, SCM_TOKEN_FILE_VAR, SCM_TOKEN_VAR,
};
use crate::cli_gitea;
use crate::config;
use crate::debug::{strip_terminal_controls_marked, Debug};
use crate::error::{ErrorKind, GeectlError};
use crate::git_runner::{git_error, run_git};
use crate::gitea::{
    looks_like_commit_sha, looks_like_full_commit_sha, parse_scmsync_url, validate_git_branch_name,
    validate_gitea_name, validate_gitea_team_name, validate_scmsync_base, GiteaAccess,
    GiteaAccessMode, GiteaClient, GiteaTeam, RepoCreateOptions, ScmsyncUrl, TeamCreateOptions,
    GITEA_TEAM_DESCRIPTION_MAX_LEN,
};
use crate::http::{HttpClient, Timeout, UreqClient};
use crate::obs::common::{
    parse_obsinfo_commit, parse_obsinfo_project_scmsync, parse_obsinfo_revision,
    parse_obsinfo_tracking_branch,
};
use crate::obs::maintenance::refuse_devel_project_target;
use crate::obs::{
    parse_package_meta, parse_project_meta, validate_meta_file_roles, validate_role,
    AddChannelsOptions, AddContainersOptions, AggregateOptions, BuildFlag, CreatePackageOptions,
    CreateTokenOptions, CreatedToken, DeletePackageOptions, DeleteProjectOptions, DevelGuardBypass,
    DownloadMaster, DryRun, ExpandedLink, FilePatch, FilePatchStatus, HistoryEntry, NamedRole,
    ObsClient, Owner, PackageDiff, PackageDiffStatus, PackageMatch, PackageMeta, Person,
    ProductVersion, ProjectMatch, ProjectMeta, ReleaseOptions, ReleaseTarget, Repository,
    RepositoryDownload, RevisionPatch, RevisionRange, RevisionSpec, RoleGrant, ScmsyncProjectList,
    SourceFile, StagedRequest, StagingProject, StagingReadOptions, TokenEntry, TokenOperation,
    FACTORY_PROJECT,
};
use crate::obs_name::valid_obs_name;
use crate::url::normalize_authority;
use crate::working_copy::{
    check_file_names, download_verified, ensure_commit_identity, token_env, GiteaAuth,
};
use clap::Subcommand;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The `remote` command group: inspection of the OBS source tree,
/// and the mutations that change it.
#[derive(Debug, Subcommand)]
pub enum RemoteCommand {
    /// Print a source file to standard output. Text only: the
    /// library reads the file as a UTF-8 string, so a binary file
    /// fails the call with a server error ("response body is not
    /// valid UTF-8") instead of printing bytes.
    Cat {
        /// The project the package lives in.
        project: String,
        /// The package the file lives in.
        package: String,
        /// The file to print.
        file: String,
        /// Print the file as of this revision (default: latest):
        /// a revision number or a srcmd5 (the source checksum of a revision, as `remote package-log` reports it in JSON).
        #[arg(long)]
        rev: Option<String>,
    },
    /// Download a source file to a local path. The binary counterpart
    /// of `cat`: the library streams the file to disk instead of
    /// reading it as a UTF-8 string, so a binary file (a source
    /// tarball) downloads instead of failing the UTF-8 check, and a
    /// file larger than the transport's 100 MiB body cap downloads
    /// instead of failing. A read: `--live` is ignored, like `cat`.
    Download {
        /// The project the package lives in.
        project: String,
        /// The package the file lives in.
        package: String,
        /// The file to download.
        file: String,
        /// Download the file as of this revision (default: latest):
        /// a revision number or a srcmd5 (the source checksum of a revision, as `remote package-log` reports it in JSON).
        #[arg(long)]
        rev: Option<String>,
        /// Where to write the downloaded bytes.
        #[arg(long)]
        output: PathBuf,
    },
    /// List the files of a package.
    ListFiles {
        /// The project the package lives in.
        project: String,
        /// The package to list.
        package: String,
        /// List the files as of this revision (default: latest):
        /// a revision number or a srcmd5 (the source checksum of a revision, as `remote package-log` reports it in JSON).
        #[arg(long)]
        rev: Option<String>,
        /// Include files from deleted revisions in the listing: the
        /// files of a deleted package, for asking whether a project
        /// ever held it. Requires OBS credentials: the deleted
        /// listing reads the authenticated source route.
        #[arg(long)]
        include_deleted: bool,
    },
    /// List the packages of a project.
    ListPackages {
        /// The project to list.
        project: String,
    },
    /// List the top-level projects on the instance.
    ListProjects,
    /// List the staging projects of a workflow project.
    ListStagingProjects {
        /// The workflow project the staging projects belong to.
        project: String,
        /// Leave out the staged, untracked, and obsolete request
        /// lists.
        #[arg(long)]
        no_requests: bool,
        /// Leave out the overall state of each staging project.
        #[arg(long)]
        no_status: bool,
    },
    /// Show one staging project of a workflow project.
    StagingProject {
        /// The workflow project the staging project belongs to.
        project: String,
        /// The staging project name.
        name: String,
        /// Leave out the staged, untracked, and obsolete request
        /// lists.
        #[arg(long)]
        no_requests: bool,
        /// Leave out the overall state of the staging project.
        #[arg(long)]
        no_status: bool,
    },
    /// Show the commit history of a package.
    PackageLog {
        /// The project the package lives in.
        project: String,
        /// The package to show the history of.
        package: String,
        /// Only entries in this revision range (`FROM:TO`, either side
        /// may be empty; a side is a revision number or a srcmd5 (the source checksum of a revision, as `remote package-log` reports it in JSON)).
        #[arg(long)]
        range: Option<String>,
        /// At most this many entries.
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Show the per-file diff of one revision against the previous one.
    /// Computed client-side from per-file reads (the library lists both
    /// revisions and cats each changed file); a differing binary file
    /// fails the call.
    RevisionPatch {
        /// The project the package lives in.
        project: String,
        /// The package to diff.
        package: String,
        /// The revision whose changes to show.
        rev: u64,
    },
    /// Show a project's meta (title, description, persons, repositories).
    ProjectMeta {
        /// The project to show.
        project: String,
    },
    /// Set a project's meta, field by field or whole from a file. A
    /// mutation: dry-run is the default (only the plan is printed);
    /// `--live` performs the write. Field flags change only the
    /// given fields; the rest of the meta is kept as it is. Clear a
    /// field with `--from-file`: fields the file omits are cleared.
    ///
    /// `--from-file FILE` writes the given meta file as the whole
    /// meta instead: the file's title, description, URL, scmsync,
    /// devel project, persons, groups, and repositories replace
    /// what the server holds, and fields the file omits are cleared.
    /// The file is the typed JSON `remote project-meta` emits (an
    /// OBS XML `<project>` document stays accepted as a legacy
    /// format). The file's project name must match the project.
    /// Settings outside the typed meta (locks, publish and build
    /// flags) survive, as in the field-wise write. `--from-file`
    /// conflicts with every field and person flag.
    ///
    /// `--add-person LOGIN:ROLE` grants a role to a person;
    /// `--remove-person LOGIN` removes every role that login holds.
    /// Removal applies before addition, so the pair moves a person
    /// to a new role — except a maintainer grant to someone who is
    /// not being removed, which applies first so a handover in one
    /// call keeps a maintainer. Roles: maintainer, bugowner,
    /// reviewer, reader, downloader.
    ///
    /// The field-wise write is not atomic: the field write runs
    /// first, then each person change is a separate
    /// read-modify-write, so a failure part-way leaves the earlier
    /// changes applied, with no rollback. The `--from-file` write
    /// is a single `set_project_meta` call instead — one
    /// read-modify-write, one GET and at most one PUT when live —
    /// so a failure leaves either the old meta or the file's meta,
    /// never a half-written mix. Dry-run does not read the live
    /// meta, so a removal is not validated there: a login holding
    /// no role, and the last-maintainer refusal, only fail with
    /// `--live`. A dry run
    /// performs no fetch and cannot tell a changed repository from
    /// a pre-existing one, so it validates no repositories, while
    /// `--live` validates only the repositories it changes.
    SetProjectMeta {
        /// The project whose meta is written.
        project: String,
        /// Write the given meta file as the whole meta instead of
        /// setting fields: the file is the typed JSON `remote
        /// project-meta` emits (an OBS XML `<project>` document
        /// stays accepted as a legacy format) whose name matches
        /// the project. Conflicts with every field and person flag.
        #[arg(long, conflicts_with_all = ["title", "description", "url", "scmsync", "devel_project", "add_person", "remove_person"])]
        from_file: Option<PathBuf>,
        /// The new title.
        #[arg(long, conflicts_with = "from_file")]
        title: Option<String>,
        /// The new description.
        #[arg(long, conflicts_with = "from_file")]
        description: Option<String>,
        /// The new URL.
        #[arg(long, conflicts_with = "from_file")]
        url: Option<String>,
        /// The new scmsync URL.
        #[arg(long, conflicts_with = "from_file")]
        scmsync: Option<String>,
        /// The new devel project.
        #[arg(long, conflicts_with = "from_file")]
        devel_project: Option<String>,
        /// Grant a role to a person: `LOGIN:ROLE`, repeatable.
        #[arg(long, conflicts_with = "from_file")]
        add_person: Vec<String>,
        /// Remove a person: every role the login holds, repeatable.
        #[arg(long, conflicts_with = "from_file")]
        remove_person: Vec<String>,
    },
    /// Show a package's meta (title, description, persons, devel project).
    /// Reads the authenticated route when credentials are configured,
    /// the public route otherwise.
    PackageMeta {
        /// The project the package lives in.
        project: String,
        /// The package to show.
        package: String,
    },
    /// Show whether a package is git-backed and, when it is, the
    /// scmsync URL it syncs from with the repo and branch it
    /// tracks. The meta's `<scmsync>` when present, else the
    /// `_scmsync.obsinfo` URL — so a package whose meta carries
    /// no `<scmsync>` can still report as git-backed. No scmsync
    /// anywhere is `git_backed: false`, not an error: the caller
    /// routes to OBS. Reads the authenticated route when
    /// credentials are configured, the public route otherwise.
    PackageScmsync {
        /// The project the package lives in.
        project: String,
        /// The package to show.
        package: String,
    },
    /// Set a package's meta, field by field or whole from a file. A
    /// mutation: dry-run is the default (only the plan is printed);
    /// `--live` performs the write. Field flags change only the
    /// given fields; the rest of the meta is kept as it is. Clear a
    /// field with `--from-file`: fields the file omits are cleared.
    ///
    /// `--from-file FILE` writes the given meta file as the whole
    /// meta instead: the file's title, description, URL, scmsync,
    /// release name, devel project and package, persons, groups, and
    /// build flags replace what the server holds, and fields the file
    /// omits are cleared. The file is the typed JSON `remote package-meta`
    /// emits (an OBS XML `<package>` document stays accepted as a
    /// legacy format). The file's package name and project must
    /// match the package. Settings outside the typed meta survive,
    /// as in the field-wise write. `--from-file` conflicts with
    /// every field and person flag.
    ///
    /// `--add-person LOGIN:ROLE` grants a role to a person;
    /// `--remove-person LOGIN` removes every role that login holds.
    /// Removal applies before addition, so the pair moves a person
    /// to a new role. There is no last-maintainer refusal on a
    /// package: the project maintainers still cover it. Roles:
    /// maintainer, bugowner, reviewer, reader, downloader.
    ///
    /// The field-wise write is not atomic: the field write runs
    /// first, then each person change is a separate
    /// read-modify-write, so a failure part-way leaves the earlier
    /// changes applied, with no rollback. The `--from-file` write
    /// is a single `set_package_meta` call instead — one
    /// read-modify-write, one GET and at most one PUT when live —
    /// so a failure leaves either the old meta or the file's meta,
    /// never a half-written mix. Dry-run does not read the live
    /// meta, so a removal is not validated there: a login holding
    /// no role only fails with `--live`.
    SetPackageMeta {
        /// The project the package lives in.
        project: String,
        /// The package whose meta is written.
        package: String,
        /// Write the given meta file as the whole meta instead of
        /// setting fields: the file is the typed JSON `remote
        /// package-meta` emits (an OBS XML `<package>` document
        /// stays accepted as a legacy format) whose name and
        /// project match the package. Conflicts with every field
        /// and person flag.
        #[arg(long, conflicts_with_all = ["title", "description", "url", "scmsync", "releasename", "devel_project", "devel_package", "add_person", "remove_person"])]
        from_file: Option<PathBuf>,
        /// The new title.
        #[arg(long, conflicts_with = "from_file")]
        title: Option<String>,
        /// The new description.
        #[arg(long, conflicts_with = "from_file")]
        description: Option<String>,
        /// The new URL.
        #[arg(long, conflicts_with = "from_file")]
        url: Option<String>,
        /// The new scmsync URL.
        #[arg(long, conflicts_with = "from_file")]
        scmsync: Option<String>,
        /// The new release name.
        #[arg(long, conflicts_with = "from_file")]
        releasename: Option<String>,
        /// The new devel project.
        #[arg(long, conflicts_with = "from_file")]
        devel_project: Option<String>,
        /// The new devel package. Needs `--devel-project` unless the
        /// package already has a devel project.
        #[arg(long, conflicts_with = "from_file")]
        devel_package: Option<String>,
        /// Grant a role to a person: `LOGIN:ROLE`, repeatable.
        #[arg(long, conflicts_with = "from_file")]
        add_person: Vec<String>,
        /// Remove a person: every role the login holds, repeatable.
        #[arg(long, conflicts_with = "from_file")]
        remove_person: Vec<String>,
        /// Bypass the opt-in devel-project write guard
        /// (`GEECTL_GUARD_DEVEL_WRITES=1`): write the meta into
        /// the package's devel project directly. Without it, an
        /// opted-in guard refuses the write.
        #[arg(long)]
        force: bool,
    },
    /// Update a package's meta from its spec file. A mutation:
    /// dry-run is the default (only the plan is printed); `--live`
    /// performs the update. The spec file is found by listing the
    /// package files when exactly one `*.spec` exists; otherwise
    /// name it with `--spec`.
    UpdatePackageMetaFromSpec {
        /// The project the package lives in.
        project: String,
        /// The package whose meta is updated.
        package: String,
        /// The spec file to read the meta from.
        #[arg(long)]
        spec: Option<String>,
        /// Bypass the opt-in devel-project write guard
        /// (`GEECTL_GUARD_DEVEL_WRITES=1`): update the meta
        /// into the package's devel project directly. Without
        /// it, an opted-in guard refuses the update.
        #[arg(long)]
        force: bool,
    },
    /// Convert an existing OBS package to a git-backed (Gitea)
    /// package: create the Gitea repo, push the package's source
    /// to it, and wire the package to sync from it (scmsync), so
    /// the package becomes git-backed. The OBS source stays the
    /// sync target (OBS keeps the files, synced from Gitea) — a
    /// conversion to git-backed, not a move off OBS. A mutation:
    /// dry-run is the default (only the plan is printed); `--live`
    /// performs the conversion. Refuses when the package is
    /// already git-backed or linked.
    ConvertToGitea {
        /// The project the package lives in.
        project: String,
        /// The package to convert.
        package: String,
        /// The Gitea repository name; the package name when unset.
        /// Created under the token owner's account, or in the
        /// named org with `--org`.
        #[arg(long)]
        repo: Option<String>,
        /// Create the repository in this organization instead of
        /// under the token owner's account. An org repo has more
        /// than one owner who can unblock it; a repo under one
        /// account has a single owner, so the org form is the valid
        /// one for shared devel git source. The conversion copies
        /// the package's OBS maintainers into a team in the org
        /// with write access to the repo; pass --force to confirm
        /// the grant. A same-named team is reused only when it grants
        /// exactly write on the repo code, and no read, admin or owner
        /// grant on any other permission unit, with no members outside
        /// the package's maintainers.
        #[arg(long)]
        org: Option<String>,
        /// The branch the source lands on; `main` when unset. The
        /// repo is created with this default branch, and the
        /// package tracks it.
        #[arg(long)]
        branch: Option<String>,
        /// A short description for the new repository.
        #[arg(long)]
        description: Option<String>,
        /// Create a private repository; public by default.
        #[arg(long)]
        private: bool,
        /// The Gitea instance alias for the repo and the push; the
        /// configured default when unset.
        #[arg(long)]
        gitea_instance: Option<String>,
        /// The base URL the OBS backend fetches the scmsync repo
        /// from; the clone URL's base when unset. Set it when the
        /// backend reaches Gitea by another name than the clone
        /// URL carries: a test instance wires the Gitea container
        /// by name (`http://geectl-gitea-live:3000`) while the
        /// clone URL names loopback, which the backend container
        /// cannot fetch.
        #[arg(long)]
        scmsync_base: Option<String>,
        /// Bypass the opt-in devel-project write guard
        /// (`GEECTL_GUARD_DEVEL_WRITES=1`) for the scmsync meta
        /// write. Without it, an opted-in guard refuses the
        /// conversion of a package living in its devel project.
        /// It also confirms the org team grant for `--org`
        /// conversions.
        #[arg(long)]
        force: bool,
    },
    /// Search packages by name. Substring matches on name, title, and
    /// description by default; `--exact` keeps only exact-name matches
    /// (the filter runs client-side). With `--devel-project`, only packages developed
    /// in that project; without a term, every package the devel
    /// project develops.
    SearchPackages {
        /// The search term; required unless `--devel-project` is given.
        #[arg(required_unless_present = "devel_project")]
        term: Option<String>,
        /// Only show packages whose name is exactly the term.
        #[arg(long, requires = "term")]
        exact: bool,
        /// Only show packages developed in this project.
        #[arg(long)]
        devel_project: Option<String>,
    },
    /// List the packages a devel project develops.
    ///
    /// Only the packages Factory attributes to the project: a
    /// project's own listing also holds aggregates, links, and
    /// packages another project develops, so sweeping that list
    /// submits to the wrong project.
    DevelPackages {
        /// The devel project to list the Factory packages of.
        devel_project: String,
    },
    /// Search projects by name. Substring matches on name, title, and
    /// description by default; `--exact` keeps only exact-name matches
    /// (the filter runs client-side).
    SearchProjects {
        /// The search term.
        term: String,
        /// Only show projects whose name is exactly the term.
        #[arg(long)]
        exact: bool,
    },
    /// Search projects by a person's login: every project whose meta
    /// names the login in a role.
    SearchProjectsByPerson {
        /// The login to search projects for.
        userid: String,
    },
    /// Search packages by a person's login: every package whose meta
    /// names the login in a role.
    SearchPackagesByPerson {
        /// The login to search packages for.
        userid: String,
    },
    /// Count the projects syncing from a git URL prefix.
    CountScmsyncProjects {
        /// The git URL prefix to count projects for.
        url_prefix: String,
    },
    /// List the projects syncing from a git URL prefix.
    ListScmsyncProjects {
        /// The git URL prefix to list projects for.
        url_prefix: String,
        /// At most this many projects (default 100).
        #[arg(long)]
        limit: Option<u32>,
        /// Skip this many matching projects (default 0).
        #[arg(long)]
        offset: Option<u32>,
    },
    /// Show the owners of a package (project/package scope).
    Owners {
        /// The project the package lives in.
        project: String,
        /// The package to show the owners of.
        package: String,
        /// Show each person as `login (realname <email>)`.
        #[arg(long)]
        verbose: bool,
    },
    /// Show the owners of a binary package.
    OwnersForBinary {
        /// The binary package name.
        binary: String,
        /// Show each person as `login (realname <email>)`.
        #[arg(long)]
        verbose: bool,
    },
    /// Show the owners of a package by name alone, in the owner root projects.
    OwnersForPackage {
        /// The package name.
        package: String,
        /// Show each person as `login (realname <email>)`.
        #[arg(long)]
        verbose: bool,
    },
    /// Show the maintainers of a package.
    Maintainers {
        /// The project the package lives in.
        project: String,
        /// The package to show the maintainers of.
        package: String,
    },
    /// Show the maintainers of a package from both indexes at
    /// once: the OBS owners filtered to role `maintainer`, and the
    /// git `_maintainership.json` entry for the package in the repo
    /// holding the package's maintainership: the project repo when
    /// the project syncs from one repo, else the package's own repo;
    /// read from the repo's default branch, like `gitea maintainers`.
    /// The two sources are disjoint, so neither alone answers who
    /// maintains the package: a git-backed package has a bare OBS
    /// meta, and an OBS-native
    /// package has no git file. Each row names the indexes it came
    /// from; an OBS row that comes from the project fallback is
    /// flagged as project scope, not package scope. A package with
    /// no scmsync URL has no git side; a repo without the file, or
    /// a file without an entry for the package, contributes
    /// nothing. Needs OBS credentials; a scmsync-backed package
    /// also needs a Gitea token for the repo's host.
    MaintainersUnion {
        /// The project the package lives in.
        project: String,
        /// The package to show the maintainers of.
        package: String,
    },
    /// Show a user's full name, email, and account state.
    /// Without a login, the authenticated user; any login is
    /// accepted. `whoami` is an alias: with no login, the same
    /// identity read as `gitea whoami`.
    #[command(visible_alias = "whoami")]
    Whois {
        /// The login name to look up; without one, the
        /// authenticated user.
        login: Option<String>,
    },
    /// List the members of a group: the logins of its members,
    /// in server order. The membership read a consumer uses to
    /// prove the acting identity holds a group-asked review.
    GroupMembers {
        /// The group to list the members of.
        group: String,
    },
    /// Show the link target of a package, when it is a link.
    LinkTarget {
        /// The project the package lives in.
        project: String,
        /// The package to show the link target of.
        package: String,
    },
    /// Expand a link three ways against its baserev: the merged
    /// file listing OBS holds for the package. A branch link (a
    /// `<branch/>` patch and a baserev) merges as OBS does: a file
    /// the branch changed, added or removed against the target at
    /// baserev is the branch's; any other is the target's as it is
    /// now, or at the link's rev. A plain link overlays the
    /// package's own files on the target's. A package that is not
    /// a link lists its own files.
    ExpandLink {
        /// The project the package lives in.
        project: String,
        /// The package to expand.
        package: String,
        /// Expand the link as of this revision (default: latest):
        /// a revision number or a srcmd5 (the source checksum of a revision, as `remote package-log` reports it in JSON).
        #[arg(long)]
        rev: Option<String>,
    },
    /// Diff two projects, package by package. Computed client-side:
    /// the library lists both projects and reads every file of every
    /// differing package, so a large diff issues many requests and a
    /// differing binary file fails the call.
    ProjectDiff {
        /// The old project.
        old: String,
        /// The new project.
        new: String,
        /// Only include packages with these exact names (repeatable).
        #[arg(long)]
        include: Vec<String>,
        /// Exclude packages with these exact names (repeatable).
        #[arg(long)]
        exclude: Vec<String>,
        /// Annotate differing packages with their open submit requests.
        #[arg(long)]
        annotate_requests: bool,
    },
    /// Diff two packages, file by file. Computed client-side: the
    /// library diffs the two file lists and cats each changed file,
    /// so a differing binary file fails the call.
    DiffPackages {
        /// The old project.
        old_project: String,
        /// The old package.
        old_package: String,
        /// The new project.
        new_project: String,
        /// The new package.
        new_package: String,
    },
    /// Show the devel project and devel package of a package,
    /// when it has one.
    DevelProject {
        /// The package to look up.
        package: String,
        /// The target project the package lives in (default:
        /// openSUSE:Factory).
        #[arg(long)]
        target_project: Option<String>,
    },
    /// Show the package's version in every still-supported product
    /// (Factory, Leap, SLE Backports, SLFO): the version matrix a
    /// CVE triage or an update decision reads before judging
    /// whether a fix has landed everywhere. A product that does not
    /// carry the package reports no version.
    Versions {
        /// The package to look up.
        package: String,
    },
    /// Add a repository to a project. A mutation: dry-run is the
    /// default (only the plan is printed); `--live` performs the
    /// addition.
    RepoAdd {
        /// The project to add the repository to.
        project: String,
        /// The repository name.
        name: String,
        /// An architecture the repository builds for (repeatable;
        /// at least one is required).
        #[arg(long, required = true)]
        arch: Vec<String>,
        /// A rebuild source as `PROJECT/REPOSITORY` (repeatable; at
        /// least one is required).
        #[arg(long, required = true)]
        path: Vec<String>,
        /// Disable publishing for the added repository.
        #[arg(long)]
        disable_publish: bool,
    },
    /// Remove a repository from a project. A mutation: dry-run is
    /// the default (only the plan is printed); `--live` performs
    /// the removal. Removing a repository that is not there succeeds.
    RepoRemove {
        /// The project to remove the repository from.
        project: String,
        /// The repository name.
        name: String,
    },
    /// Disable a repository for one package's builds. A mutation:
    /// dry-run is the default (only the plan is printed); `--live`
    /// performs the disable. The repository stays in the project
    /// and every other package is unaffected: only the named
    /// package stops building in it. The repository must be one of
    /// the project's repositories. Disabling a repository that is
    /// already disabled for the package succeeds and reports no
    /// change. The inverse is `repo-enable`.
    RepoDisable {
        /// The project the package lives in.
        project: String,
        /// The package to disable the repository for.
        package: String,
        /// The repository name.
        name: String,
        /// Bypass the opt-in devel-project write guard
        /// (`GEECTL_GUARD_DEVEL_WRITES=1`): write the meta into
        /// the package's devel project directly. Without it, an
        /// opted-in guard refuses the write.
        #[arg(long)]
        force: bool,
    },
    /// Re-enable a repository for one package's builds. A mutation:
    /// dry-run is the default (only the plan is printed); `--live`
    /// performs the re-enable. The repository-scoped disable for
    /// the package is removed, so the package builds in it again.
    /// Re-enabling a repository that is not disabled for the
    /// package succeeds and reports no change. The inverse is
    /// `repo-disable`.
    RepoEnable {
        /// The project the package lives in.
        project: String,
        /// The package to re-enable the repository for.
        package: String,
        /// The repository name.
        name: String,
        /// Bypass the opt-in devel-project write guard
        /// (`GEECTL_GUARD_DEVEL_WRITES=1`): write the meta into
        /// the package's devel project directly. Without it, an
        /// opted-in guard refuses the write.
        #[arg(long)]
        force: bool,
    },
    /// Upload a file into a package. A mutation: dry-run is the
    /// default (only the plan is printed); `--live` performs the
    /// upload. The local file is read from `--from`; `--binary`
    /// uploads bytes instead of text.
    UploadFile {
        /// The project the package lives in.
        project: String,
        /// The package to upload into.
        package: String,
        /// The file name on the server.
        file: String,
        /// The local file to read the content from.
        #[arg(long)]
        from: PathBuf,
        /// Upload bytes instead of text: a binary file uploads
        /// instead of failing the UTF-8 check a text upload would hit.
        #[arg(long)]
        binary: bool,
        /// Bypass the opt-in devel-project write guard
        /// (`GEECTL_GUARD_DEVEL_WRITES=1`): upload into the
        /// package's devel project directly. Without it, an
        /// opted-in guard refuses the upload.
        #[arg(long)]
        force: bool,
    },
    /// Create a project. A mutation: dry-run is the default (only
    /// the plan is printed); `--live` performs the creation.
    CreateProject {
        /// The project to create.
        project: String,
        /// The project title.
        #[arg(long)]
        title: String,
        /// The project description.
        #[arg(long)]
        description: String,
    },
    /// Create a package. A mutation: dry-run is the default (only
    /// the plan is printed); `--live` performs the creation.
    /// Without `--scmsync` and `--force` the package is created
    /// directly; with either, the creation goes through the options
    /// form, which refuses an existing package unless `--force` is
    /// set and refuses a project managed in git.
    CreatePackage {
        /// The project to create the package in.
        project: String,
        /// The package to create.
        package: String,
        /// The package title.
        #[arg(long)]
        title: String,
        /// The package description.
        #[arg(long)]
        description: String,
        /// The git repository and branch the package syncs its
        /// sources from, as `url#branch`.
        #[arg(long)]
        scmsync: Option<String>,
        /// Overwrite the package when it already exists.
        #[arg(long)]
        force: bool,
    },
    /// Create an operation-scoped trigger token for the
    /// authenticated user. A mutation: dry-run is the default (only
    /// the plan is printed); `--live` performs the creation. The
    /// secret prints once, at creation: store it now. Project and
    /// package go together: give both
    /// to scope the token to a package, or neither for a global
    /// token.
    CreateToken {
        /// The operation the token authorises: runservice, rebuild,
        /// release, or workflow.
        #[arg(long, value_enum)]
        operation: TokenOperation,
        /// The project of the package the token is scoped to.
        #[arg(long)]
        project: Option<String>,
        /// The package the token is scoped to.
        #[arg(long)]
        package: Option<String>,
        /// A description identifying the token, at most 64 characters.
        #[arg(long)]
        description: Option<String>,
        /// The SCM personal access token OBS uses to talk to the SCM
        /// on the user's behalf. Workflow tokens only. The flag wins
        /// over the environment; without it, `GEECTL_SCM_TOKEN` (or
        /// `GEECTL_SCM_TOKEN_FILE`, a file whose whole content is the
        /// token) supplies it, so the secret stays out of `ps` and
        /// shell history.
        #[arg(long)]
        scm_token: Option<String>,
    },
    /// List the authenticated user's operation-scoped tokens.
    /// A read, always live.
    ListTokens,
    /// Delete one of the authenticated user's operation-scoped
    /// tokens, by id. A mutation: dry-run is the default (only
    /// the plan is printed); `--live` performs the deletion.
    DeleteToken {
        /// The id of the token to delete.
        id: u64,
    },
    /// Delete a package. A mutation: dry-run is the default (only
    /// the plan is printed); `--live` performs the deletion.
    /// Without `--force` a package with open submit requests is
    /// refused. A package that is the devel package of another
    /// package is refused, with or without `--force`: move the
    /// devel link first with change_devel.
    DeletePackage {
        /// The project the package lives in.
        project: String,
        /// The package to delete.
        package: String,
        /// Delete even when open submit requests involve the package.
        #[arg(long)]
        force: bool,
        /// A message recorded on the delete.
        #[arg(long = "comment", alias = "message", value_name = "COMMENT")]
        message: Option<String>,
    },
    /// Delete a `_link` file from a package. A mutation: dry-run is
    /// the default (only the plan is printed); `--live` performs the
    /// deletion. The package keeps its files and meta, but stops
    /// tracking the source.
    DeleteLink {
        /// The project the package lives in.
        project: String,
        /// The package whose `_link` is deleted.
        package: String,
    },
    /// Delete a file from a package. A mutation: dry-run is the
    /// default (only the plan is printed); `--live` performs the
    /// deletion. The general form of `delete-link`: deleting `_link`
    /// here issues the same delete as `delete-link`. Deleting a file
    /// that is already gone is refused by the server (NotFound). The
    /// server records the delete with the fixed comment
    /// `removed <file>`; there is no `--comment` option, unlike `delete-package` — the asymmetry is intentional.
    DeleteFile {
        /// The project the package lives in.
        project: String,
        /// The package the file lives in.
        package: String,
        /// The file to delete.
        file: String,
        /// Bypass the opt-in devel-project write guard
        /// (`GEECTL_GUARD_DEVEL_WRITES=1`): delete from the
        /// package's devel project directly. Without it, an
        /// opted-in guard refuses the delete.
        #[arg(long)]
        force: bool,
    },
    /// Delete a project. A mutation: dry-run is the default (only
    /// the plan is printed); `--live` performs the deletion.
    /// Without `--recursive` a project holding packages is refused.
    DeleteProject {
        /// The project to delete.
        project: String,
        /// Delete the project with all its packages.
        #[arg(long)]
        recursive: bool,
        /// Ignore other projects depending on this one.
        #[arg(long)]
        force: bool,
        /// A comment recorded on the delete.
        #[arg(long)]
        comment: Option<String>,
    },
    /// Restore a deleted package. A mutation: dry-run is the
    /// default (only the plan is printed); `--live` performs the
    /// restore.
    UndeletePackage {
        /// The project the package lives in.
        project: String,
        /// The package to restore.
        package: String,
        /// Bypass the opt-in devel-project write guard
        /// (`GEECTL_GUARD_DEVEL_WRITES=1`): restore into the
        /// package's devel project directly. Without it, an
        /// opted-in guard refuses the restore.
        #[arg(long)]
        force: bool,
    },
    /// Restore a deleted project. A mutation: dry-run is the
    /// default (only the plan is printed); `--live` performs the
    /// restore.
    UndeleteProject {
        /// The project to restore.
        project: String,
    },
    /// Aggregate a package's binaries into another package. A
    /// mutation: dry-run is the default (only the plan is printed);
    /// `--live` performs the aggregation. The target package is
    /// created from the source package's meta when it does not exist
    /// yet; an `_aggregate` file that already exists is refused.
    AggregatePackage {
        /// The project the source package lives in.
        source_project: String,
        /// The source package.
        source_package: String,
        /// The project the target package lives in.
        target_project: String,
        /// The target package.
        target_package: String,
        /// Map a source repository to a target repository, as
        /// `SOURCE=TARGET` (repeatable).
        #[arg(long)]
        repository_map: Vec<String>,
        /// Aggregate binaries only, not the sources.
        #[arg(long)]
        no_sources: bool,
        /// Disable publishing of the aggregate package.
        #[arg(long)]
        disable_publish: bool,
    },
    /// Release a package's sources and binaries. A mutation:
    /// dry-run is the default (only the plan is printed); `--live`
    /// performs the release. A release to a target project needs a
    /// repository and a target repository.
    ReleasePackage {
        /// The project the package lives in.
        project: String,
        /// The package to release.
        package: String,
        /// Release only binaries from this repository.
        #[arg(long)]
        repository: Option<String>,
        /// Release only binaries for this architecture.
        #[arg(long)]
        arch: Option<String>,
        /// Release only to this project.
        #[arg(long)]
        target_project: Option<String>,
        /// Release only to this repository in the target project.
        #[arg(long)]
        target_repository: Option<String>,
        /// Rename binaries during the release using this release tag.
        #[arg(long)]
        set_release: Option<String>,
        /// Run the release immediately instead of queueing it as a job.
        #[arg(long)]
        no_delay: bool,
    },
    /// Release a whole project's sources and binaries. A mutation:
    /// dry-run is the default (only the plan is printed); `--live`
    /// performs the release. A release to a target project needs a
    /// repository and a target repository.
    ReleaseProject {
        /// The project to release.
        project: String,
        /// Release only binaries from this repository.
        #[arg(long)]
        repository: Option<String>,
        /// Release only binaries for this architecture.
        #[arg(long)]
        arch: Option<String>,
        /// Release only to this project.
        #[arg(long)]
        target_project: Option<String>,
        /// Release only to this repository in the target project.
        #[arg(long)]
        target_repository: Option<String>,
        /// Rename binaries during the release using this release tag.
        #[arg(long)]
        set_release: Option<String>,
        /// Run the release immediately instead of queueing it as a job.
        #[arg(long)]
        no_delay: bool,
    },
    /// Lock a project or a package. A mutation: dry-run is the
    /// default (only the plan is printed); `--live` performs the
    /// lock. A project lock records the message on the lock; a
    /// package lock sends it but the server does not record it.
    Lock {
        /// The project to lock.
        project: String,
        /// The package to lock. Omit to lock the whole project.
        package: Option<String>,
        /// A message for the lock. A project lock records it; a
        /// package lock's message is not recorded — there is no
        /// package-scope lock command.
        #[arg(long = "comment", alias = "message", value_name = "COMMENT")]
        message: Option<String>,
    },
    /// Unlock a project or a package. A mutation: dry-run is the
    /// default (only the plan is printed); `--live` performs the
    /// unlock. The message is required: the server refuses an
    /// unlock without a comment.
    Unlock {
        /// The project to unlock.
        project: String,
        /// The package to unlock. Omit to unlock the whole project.
        package: Option<String>,
        /// A message recorded on the unlock.
        #[arg(long = "comment", alias = "message", value_name = "COMMENT")]
        message: String,
    },
    /// Add the channels defined for a project or a package. A
    /// mutation: dry-run is the default (only the plan is printed);
    /// `--live` performs the addition. A project or package with
    /// no channels defined is a no-op.
    AddChannels {
        /// The project to add channels to.
        project: String,
        /// The package to add channels to. Omit for the whole project.
        package: Option<String>,
        /// Enable all added channels including the ones disabled by
        /// default. Cannot combine with `--skip-disabled`.
        #[arg(long, conflicts_with = "skip_disabled")]
        enable_all: bool,
        /// Skip disabled channels: add the channel packages but not
        /// their repositories. Cannot combine with `--enable-all`.
        #[arg(long, conflicts_with = "enable_all")]
        skip_disabled: bool,
    },
    /// Add the maintained containers for a package. A mutation:
    /// dry-run is the default (only the plan is printed); `--live`
    /// performs the addition.
    AddContainers {
        /// The project the package lives in.
        project: String,
        /// The package to add containers for.
        package: String,
        /// Extend the package names with the container names.
        #[arg(long)]
        extend_package_names: bool,
    },
}

/// Whether the command is a mutation: it writes to OBS, so it
/// needs credentials when live and plans without them in
/// dry-run. The enumeration of the mutations, used by
/// `remote_credentials_discarded`; keep it in sync with the
/// mutation arms of `remote_requires_credentials`, which lists
/// them explicitly so a new variant fails to compile until it is
/// classified.
fn remote_is_mutation(command: &RemoteCommand) -> bool {
    matches!(
        command,
        RemoteCommand::RepoAdd { .. }
            | RemoteCommand::RepoRemove { .. }
            | RemoteCommand::RepoDisable { .. }
            | RemoteCommand::RepoEnable { .. }
            | RemoteCommand::UploadFile { .. }
            | RemoteCommand::CreateProject { .. }
            | RemoteCommand::CreatePackage { .. }
            | RemoteCommand::CreateToken { .. }
            | RemoteCommand::DeleteToken { .. }
            | RemoteCommand::SetProjectMeta { .. }
            | RemoteCommand::SetPackageMeta { .. }
            | RemoteCommand::UpdatePackageMetaFromSpec { .. }
            | RemoteCommand::ConvertToGitea { .. }
            | RemoteCommand::DeletePackage { .. }
            | RemoteCommand::DeleteLink { .. }
            | RemoteCommand::DeleteFile { .. }
            | RemoteCommand::DeleteProject { .. }
            | RemoteCommand::UndeletePackage { .. }
            | RemoteCommand::UndeleteProject { .. }
            | RemoteCommand::AggregatePackage { .. }
            | RemoteCommand::ReleasePackage { .. }
            | RemoteCommand::ReleaseProject { .. }
            | RemoteCommand::Lock { .. }
            | RemoteCommand::Unlock { .. }
            | RemoteCommand::AddChannels { .. }
            | RemoteCommand::AddContainers { .. }
    )
}

/// Whether the command requires credentials to run: the live
/// mutations, which write to OBS; the reads whose library
/// methods refuse without credentials — `ListTokens` reads the
/// caller's own tokens; `ListProjects` and `PackageLog` have no
/// public route; the search reads (`SearchPackages`, both the
/// plain search and `--devel-project`, `SearchProjects`,
/// `SearchProjectsByPerson`, `SearchPackagesByPerson`,
/// `DevelPackages`), the owners reads (`Owners`,
/// `OwnersForBinary`, `OwnersForPackage`, `Maintainers`),
/// `Whois`, `GroupMembers`, the staging reads
/// (`ListStagingProjects`, `StagingProject`) and the scmsync
/// searches (`CountScmsyncProjects`, `ListScmsyncProjects`)
/// refuse in the library before any request; `ListFiles` with
/// `--include-deleted` and `ProjectDiff` with
/// `--annotate-requests` read authenticated routes; and
/// `MaintainersUnion` needs OBS credentials for the owners read.
/// Every other command completes without credentials — the
/// public reads always, the dual-route reads (`ProjectMeta`,
/// `PackageMeta`, `PackageScmsync`) on the public route — so the
/// strict resolve is skipped for them when nothing is set
/// anywhere (see `remote_skip_credential_resolve`): absent is
/// not misconfigured. The match is exhaustive on purpose, with
/// no wildcard: a new `RemoteCommand` variant fails to compile
/// here until it is classified, so a future read that needs
/// credentials cannot silently default to lenient.
fn remote_requires_credentials(command: &RemoteCommand, live: bool) -> bool {
    match command {
        RemoteCommand::RepoAdd { .. }
        | RemoteCommand::RepoRemove { .. }
        | RemoteCommand::RepoDisable { .. }
        | RemoteCommand::RepoEnable { .. }
        | RemoteCommand::UploadFile { .. }
        | RemoteCommand::CreateProject { .. }
        | RemoteCommand::CreatePackage { .. }
        | RemoteCommand::CreateToken { .. }
        | RemoteCommand::DeleteToken { .. }
        | RemoteCommand::SetProjectMeta { .. }
        | RemoteCommand::SetPackageMeta { .. }
        | RemoteCommand::UpdatePackageMetaFromSpec { .. }
        | RemoteCommand::ConvertToGitea { .. }
        | RemoteCommand::DeletePackage { .. }
        | RemoteCommand::DeleteLink { .. }
        | RemoteCommand::DeleteFile { .. }
        | RemoteCommand::DeleteProject { .. }
        | RemoteCommand::UndeletePackage { .. }
        | RemoteCommand::UndeleteProject { .. }
        | RemoteCommand::AggregatePackage { .. }
        | RemoteCommand::ReleasePackage { .. }
        | RemoteCommand::ReleaseProject { .. }
        | RemoteCommand::Lock { .. }
        | RemoteCommand::Unlock { .. }
        | RemoteCommand::AddChannels { .. }
        | RemoteCommand::AddContainers { .. } => live,
        RemoteCommand::ListFiles {
            include_deleted, ..
        } => *include_deleted,
        RemoteCommand::ProjectDiff {
            annotate_requests, ..
        } => *annotate_requests,
        RemoteCommand::ListTokens
        | RemoteCommand::ListProjects
        | RemoteCommand::PackageLog { .. }
        | RemoteCommand::MaintainersUnion { .. }
        | RemoteCommand::SearchPackages { .. }
        | RemoteCommand::SearchProjects { .. }
        | RemoteCommand::SearchProjectsByPerson { .. }
        | RemoteCommand::SearchPackagesByPerson { .. }
        | RemoteCommand::DevelPackages { .. }
        | RemoteCommand::Owners { .. }
        | RemoteCommand::OwnersForBinary { .. }
        | RemoteCommand::OwnersForPackage { .. }
        | RemoteCommand::Maintainers { .. }
        | RemoteCommand::Whois { .. }
        | RemoteCommand::GroupMembers { .. }
        | RemoteCommand::ListStagingProjects { .. }
        | RemoteCommand::StagingProject { .. }
        | RemoteCommand::CountScmsyncProjects { .. }
        | RemoteCommand::ListScmsyncProjects { .. } => true,
        RemoteCommand::Cat { .. }
        | RemoteCommand::Download { .. }
        | RemoteCommand::ListPackages { .. }
        | RemoteCommand::LinkTarget { .. }
        | RemoteCommand::ExpandLink { .. }
        | RemoteCommand::DevelProject { .. }
        | RemoteCommand::RevisionPatch { .. }
        | RemoteCommand::DiffPackages { .. }
        | RemoteCommand::ProjectMeta { .. }
        | RemoteCommand::PackageMeta { .. }
        | RemoteCommand::PackageScmsync { .. }
        | RemoteCommand::Versions { .. } => false,
    }
}

fn remote_skip_credential_resolve(
    command: &RemoteCommand,
    live: bool,
    instances: &[(String, String)],
) -> Result<bool, GeectlError> {
    Ok(!remote_requires_credentials(command, live)
        && !EnvObsAuth::obs_has_any_credential(instances)?)
}

/// Whether the command runs without the resolved credentials:
/// the public reads always and the mutations in dry-run. This
/// governs only the client construction in `run_remote` — a
/// listed command's client carries no credentials, so it can
/// only take a public route. It does NOT govern the eager
/// credential resolve: that skip is `remote_requires_credentials`
/// (inverted), because a read that falls back to public without
/// credentials still takes the authenticated route when they are
/// configured. The fallthrough is `false`: an unlisted command
/// uses the credentials. PackageMeta and ProjectMeta are not
/// among them: they take the authenticated route when credentials
/// are configured, the public route otherwise (see
/// `package_meta_for_read` and `project_meta_for_read`).
fn remote_credentials_discarded(command: &RemoteCommand, live: bool) -> bool {
    match command {
        RemoteCommand::Cat { .. }
        | RemoteCommand::Download { .. }
        | RemoteCommand::ListPackages { .. }
        | RemoteCommand::LinkTarget { .. }
        | RemoteCommand::ExpandLink { .. }
        | RemoteCommand::DevelProject { .. }
        | RemoteCommand::RevisionPatch { .. }
        | RemoteCommand::DiffPackages { .. } => true,
        RemoteCommand::ListFiles {
            include_deleted, ..
        } => !*include_deleted,
        RemoteCommand::ProjectDiff {
            annotate_requests, ..
        } => !*annotate_requests,
        _ if remote_is_mutation(command) => !live,
        _ => false,
    }
}

/// Read a package's meta for `remote package-meta`: the
/// authenticated route when the client carries credentials, the
/// public route otherwise. The public route caches a 404 for a
/// package created after an earlier read of the same name, so a
/// credentialed caller must never rely on it — and the
/// authenticated read also carries the `<scmsync>` element the
/// public route omits. Checkout takes the same split; this is
/// the `remote package-meta` half of it.
fn package_meta_for_read(
    client: &ObsClient,
    project: &str,
    package: &str,
) -> Result<PackageMeta, GeectlError> {
    if client.has_auth() {
        client.package_meta_authenticated(project, package)
    } else {
        client.package_meta(project, package)
    }
}

/// Read a project's meta for `remote project-meta`: the
/// authenticated route when the client carries credentials, the
/// public route otherwise. The public route caches a 404 for a
/// project created after an earlier read of the same name, so a
/// credentialed caller must never rely on it — and it answers 404
/// for a hidden (access-disabled) project even though it exists,
/// so a create-if-missing caller that trusted it would PUT bare
/// meta over it. The authenticated read also carries the
/// `<scmsync>` element the public route omits. This is the
/// `remote project-meta` half of the `package_meta_for_read` split.
fn project_meta_for_read(client: &ObsClient, project: &str) -> Result<ProjectMeta, GeectlError> {
    if client.has_auth() {
        client.project_meta_authenticated(project)
    } else {
        client.project_meta(project)
    }
}

/// Run a `remote` command, returning the JSON payload and its text
/// rendering. `live` performs the group's mutations; the reads
/// ignore it.
///
/// Credentials resolve once (see `auth::resolve_for_call`); the
/// command decides only whether the resolved credentials are used
/// — public reads and dry-run mutations plan without them (see
/// `remote_credentials_discarded`).
pub fn run_remote(
    command: RemoteCommand,
    debug: &Debug,
    live: bool,
    instance: Option<&str>,
) -> Result<(Value, String), GeectlError> {
    let http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
    let (base, instances) = obs_endpoint(instance)?;
    // Credentials resolve once (see `auth::resolve_for_call`): a
    // half-configured, conflicting, or malformed set fails fast
    // here. The command decides only whether the resolved
    // credentials are used — public reads and dry-run mutations
    // plan without them (see `remote_credentials_discarded`).
    // With `--instance` and nothing set for any scope at all,
    // the resolve is skipped for a command that does not require
    // credentials (see `remote_requires_credentials`): absent is
    // not misconfigured, and the read or plan proceeds with none
    // instead of failing the call on a credential it would not
    // use. Anything set anywhere means the alias's absence is a
    // misconfiguration, and the strict resolve fails closed
    // naming the alias's variables; a live mutation always
    // resolves strictly, so it still fails with the
    // alias-specific guidance.
    let resolved = match instance {
        Some(_) if remote_skip_credential_resolve(&command, live, &instances)? => Credentials::None,
        _ => EnvObsAuth::credentials_for_call(&base, instance, &instances)?,
    };
    let credentials = if remote_credentials_discarded(&command, live) {
        Credentials::None
    } else {
        resolved
    };
    let client =
        ObsClient::with_base_and_credentials(&http, &base, credentials)?.with_debug(debug.clone());
    match command {
        RemoteCommand::Cat {
            project,
            package,
            file,
            rev,
        } => {
            let rev = rev.as_deref().map(RevisionSpec::parse).transpose()?;
            let content = client.cat(&project, &package, &file, rev.clone())?;
            // Content commands render verbatim: the text IS the file.
            // The writer terminates the payload with a trailing newline
            // (an already-terminated payload is untouched — see
            // `terminated` in main.rs), so a file ending in a newline
            // gains no extra blank line.
            Ok(cat_result(&project, &package, &file, rev, content))
        }
        RemoteCommand::Download {
            project,
            package,
            file,
            rev,
            output,
        } => {
            let rev = rev.as_deref().map(RevisionSpec::parse).transpose()?;
            let bytes =
                client.download_source_to_file(&project, &package, &file, rev.as_ref(), &output)?;
            Ok(download_result(
                &project,
                &package,
                &file,
                rev.as_ref(),
                &output,
                bytes,
            ))
        }
        RemoteCommand::ListFiles {
            project,
            package,
            rev,
            include_deleted,
        } => {
            let rev = rev.as_deref().map(RevisionSpec::parse).transpose()?;
            let listing = client.list_files(&project, &package, rev.as_ref(), include_deleted)?;
            let payload = json!({
                "project": project,
                "package": package,
                "rev": match &rev {
                    None => Value::Null,
                    Some(RevisionSpec::Rev(n)) => json!(n),
                    Some(RevisionSpec::Md5(md5)) => json!(md5),
                    Some(RevisionSpec::Sha(sha)) => json!(sha),
                },
                "srcmd5": listing.srcmd5,
                "include_deleted": include_deleted,
                "files": listing
                    .entries
                    .iter()
                    .map(source_file_json)
                    .collect::<Vec<_>>(),
            });
            Ok((
                payload,
                with_header(
                    &format!("project: {project} package: {package}"),
                    render_source_files(&listing.entries),
                ),
            ))
        }
        RemoteCommand::ListPackages { project } => {
            let packages = client.list_packages(&project)?;
            Ok(list_packages_result(&project, packages))
        }
        RemoteCommand::ListProjects => {
            let projects = client.list_projects()?;
            let payload = json!({
                "projects": projects,
            });
            Ok((payload, render_project_names(&projects)))
        }
        RemoteCommand::ListStagingProjects {
            project,
            no_requests,
            no_status,
        } => {
            let options = StagingReadOptions {
                requests: !no_requests,
                status: !no_status,
            };
            let projects = client.list_staging_projects(&project, options)?;
            let text = with_header(
                &format!("project: {project}"),
                render_staging_projects(&projects),
            );
            let payload = json!({
                "project": project,
                "projects": projects.iter().map(staging_project_json).collect::<Vec<_>>(),
            });
            Ok((payload, text))
        }
        RemoteCommand::StagingProject {
            project,
            name,
            no_requests,
            no_status,
        } => {
            let options = StagingReadOptions {
                requests: !no_requests,
                status: !no_status,
            };
            let staging = client.staging_project(&project, &name, options)?;
            let text = with_header(
                &format!("project: {project} staging: {name}"),
                render_staging_projects(std::slice::from_ref(&staging)),
            );
            let mut payload = staging_project_json(&staging);
            payload["project"] = json!(project);
            Ok((payload, text))
        }
        RemoteCommand::PackageLog {
            project,
            package,
            range,
            limit,
        } => {
            let parsed = range.as_deref().map(RevisionRange::parse).transpose()?;
            let entries = client.package_log(&project, &package, parsed.as_ref(), limit)?;
            let payload = json!({
                "project": project,
                "package": package,
                "range": range,
                "limit": limit,
                "entries": entries.iter().map(history_entry_json).collect::<Vec<_>>(),
            });
            Ok((
                payload,
                with_header(
                    &format!("project: {project} package: {package}"),
                    render_history(&entries),
                ),
            ))
        }
        RemoteCommand::RevisionPatch {
            project,
            package,
            rev,
        } => {
            let patch = client.revision_patch(&project, &package, rev)?;
            let payload = json!({
                "project": project,
                "package": package,
                "rev": rev,
                "files": patch.files.iter().map(file_patch_json).collect::<Vec<_>>(),
            });
            let text = render_revision_patch(&patch);
            // Content stays verbatim; only the synthetic empty line
            // carries the header (design rule 1).
            let text = if patch.files.is_empty() {
                with_header(&format!("project: {project} package: {package}"), text)
            } else {
                text
            };
            Ok((payload, text))
        }
        RemoteCommand::ProjectMeta { project } => {
            let meta = project_meta_for_read(&client, &project)?;
            let payload = project_meta_json(&meta);
            Ok((payload, render_project_meta(&meta)))
        }
        RemoteCommand::PackageMeta { project, package } => {
            let meta = package_meta_for_read(&client, &project, &package)?;
            let payload = package_meta_json(&meta);
            Ok((payload, render_package_meta(&meta)))
        }
        RemoteCommand::PackageScmsync { project, package } => {
            let meta = package_meta_for_read(&client, &project, &package)?;
            // The obsinfo body travels with the URL when the URL
            // came from the fallback: its `trackingbranch:` line
            // names the branch the revision pins, which the
            // composed `{url}#{revision}` URL does not carry.
            let (scmsync, tracking_branch) =
                match client.package_scmsync_with_obsinfo(meta.scmsync, &project, &package)? {
                    Some((url, body)) => (
                        Some(url),
                        body.as_deref().and_then(parse_obsinfo_tracking_branch),
                    ),
                    None => (None, None),
                };
            let (payload, text) = package_scmsync_payload(
                &project,
                &package,
                scmsync.as_deref(),
                tracking_branch.as_deref(),
            )?;
            Ok((payload, text))
        }
        RemoteCommand::SetProjectMeta {
            project,
            title,
            description,
            url,
            scmsync,
            devel_project,
            add_person,
            remove_person,
            from_file,
        } => {
            if let Some(path) = from_file {
                let meta = read_project_meta_file(&path)?;
                let fields = vec![format!("from-file: {}", path.display())];
                let dry_run = DryRun::new(!live).with_debug(debug.clone());
                client.set_project_meta(&project, &meta, &dry_run)?;
                let plan = if dry_run.enabled() {
                    Some(dry_run.plan())
                } else {
                    None
                };
                return Ok(set_project_meta_result(
                    &meta,
                    &fields,
                    dry_run.enabled(),
                    plan,
                ));
            }
            let flags = ProjectMetaFlags {
                title,
                description,
                url,
                scmsync,
                devel_project,
                add_person: parse_person_roles(&add_person)?,
                remove_person: {
                    validate_person_logins(&remove_person)?;
                    dedupe_logins(remove_person)
                },
            };
            let fields = project_meta_fields(&flags)?;
            validate_person_roles(&flags.add_person, &format!("project {project}"))?;
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            if live {
                require_set_meta_credentials(&client, "project meta")?;
            }
            let current = if live {
                client.project_meta_authenticated(&project)?
            } else {
                empty_project_meta(&project)
            };
            let removals = if live {
                plan_project_removals(&project, &current, &flags.remove_person, &flags.add_person)?
            } else {
                Vec::new()
            };
            let mut merged = merge_project_meta(&current, &flags);
            if flags.has_fields() {
                client.set_project_meta(&project, &merged, &dry_run)?;
            }
            apply_project_person_changes(&client, &project, &removals, &flags, &dry_run)?;
            let result_meta = if flags.has_person_changes() {
                if live {
                    client.project_meta_authenticated(&project)?
                } else {
                    apply_person_adds(&mut merged.persons, &flags.add_person);
                    merged
                }
            } else {
                merged
            };
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(set_project_meta_result(
                &result_meta,
                &fields,
                dry_run.enabled(),
                plan,
            ))
        }
        RemoteCommand::SetPackageMeta {
            project,
            package,
            title,
            description,
            url,
            scmsync,
            releasename,
            devel_project,
            devel_package,
            add_person,
            remove_person,
            from_file,
            force,
        } => {
            let bypass = DevelGuardBypass::from_flag(force);
            if let Some(path) = from_file {
                let meta = read_package_meta_file(&path)?;
                let fields = vec![format!("from-file: {}", path.display())];
                let dry_run = DryRun::new(!live).with_debug(debug.clone());
                client.set_package_meta(&project, &package, &meta, &dry_run, bypass)?;
                let plan = if dry_run.enabled() {
                    Some(dry_run.plan())
                } else {
                    None
                };
                return Ok(set_package_meta_result(
                    &meta,
                    &fields,
                    dry_run.enabled(),
                    plan,
                ));
            }
            let flags = PackageMetaFlags {
                title,
                description,
                url,
                scmsync,
                releasename,
                devel_project,
                devel_package,
                add_person: parse_person_roles(&add_person)?,
                remove_person: {
                    validate_person_logins(&remove_person)?;
                    dedupe_logins(remove_person)
                },
            };
            let fields = package_meta_fields(&flags)?;
            validate_person_roles(&flags.add_person, &format!("package {project}/{package}"))?;
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            if live {
                require_set_meta_credentials(&client, "package meta")?;
            }
            let current = if live {
                client.package_meta_authenticated(&project, &package)?
            } else {
                empty_package_meta(&project, &package)
            };
            let removals = if live {
                plan_package_removals(&project, &package, &current, &flags.remove_person)?
            } else {
                Vec::new()
            };
            let mut merged = merge_package_meta(&current, &flags)?;
            if flags.has_fields() {
                client.set_package_meta(&project, &package, &merged, &dry_run, bypass)?;
            }
            apply_package_person_changes(
                &client, &project, &package, &removals, &flags, &dry_run, bypass,
            )?;
            let result_meta = if flags.has_person_changes() {
                if live {
                    client.package_meta_authenticated(&project, &package)?
                } else {
                    apply_person_adds(&mut merged.persons, &flags.add_person);
                    merged
                }
            } else {
                merged
            };
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(set_package_meta_result(
                &result_meta,
                &fields,
                dry_run.enabled(),
                plan,
            ))
        }
        RemoteCommand::UpdatePackageMetaFromSpec {
            project,
            package,
            spec,
            force,
        } => {
            let bypass = DevelGuardBypass::from_flag(force);
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            client.update_package_meta_from_spec(
                &project,
                &package,
                spec.as_deref(),
                &dry_run,
                bypass,
            )?;
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(update_package_meta_from_spec_result(
                &project,
                &package,
                &spec,
                dry_run.enabled(),
                plan,
            ))
        }
        RemoteCommand::ConvertToGitea {
            project,
            package,
            repo,
            org,
            branch,
            description,
            private,
            gitea_instance,
            scmsync_base,
            force,
        } => {
            let gitea = cli_gitea::gitea_client(&http, debug, gitea_instance.as_deref(), live)?;
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            convert_to_gitea(
                &client,
                &gitea,
                &project,
                &package,
                repo.as_deref(),
                org.as_deref(),
                branch.as_deref(),
                description.as_deref(),
                scmsync_base.as_deref(),
                private,
                force,
                &dry_run,
            )
        }
        RemoteCommand::SearchPackages {
            term,
            exact,
            devel_project,
        } => {
            let (matches, label, header) = match (term.as_deref(), devel_project.as_deref()) {
                (Some(term), Some(devel)) => (
                    client.search_packages_by_devel_project(devel, Some(term))?,
                    format!("{term} in devel project {devel}"),
                    format!("term: {term} devel-project: {devel}"),
                ),
                (None, Some(devel)) => (
                    client.search_packages_by_devel_project(devel, None)?,
                    format!("devel project {devel}"),
                    format!("devel-project: {devel}"),
                ),
                (Some(term), None) => (
                    client.search_packages(term)?,
                    term.to_string(),
                    format!("term: {term}"),
                ),
                (None, None) => {
                    return Err(GeectlError::new(
                        ErrorKind::InvalidInput,
                        "search-packages needs a term unless --devel-project is given",
                    ));
                }
            };
            let matches = match term.as_deref() {
                Some(term) => apply_exact(matches, term, exact, |match_| match_.name.as_str()),
                // `--exact` requires a term (clap), so there is
                // nothing to filter exactly on here.
                None => matches,
            };
            let payload = json!({
                "term": term,
                "exact": exact,
                "devel_project": devel_project,
                "packages": matches.iter().map(package_match_json).collect::<Vec<_>>(),
            });
            Ok((
                payload,
                with_header(&header, render_package_matches(&label, &matches)),
            ))
        }
        RemoteCommand::DevelPackages { devel_project } => {
            let packages = client.devel_packages(&devel_project)?;
            Ok(devel_packages_result(&devel_project, packages))
        }
        RemoteCommand::SearchProjects { term, exact } => {
            let matches = apply_exact(client.search_projects(&term)?, &term, exact, |match_| {
                match_.name.as_str()
            });
            let payload = json!({
                "term": term,
                "exact": exact,
                "projects": matches.iter().map(project_match_json).collect::<Vec<_>>(),
            });
            Ok((
                payload,
                with_header(
                    &format!("term: {term}"),
                    render_project_matches(&term, &matches),
                ),
            ))
        }
        RemoteCommand::SearchProjectsByPerson { userid } => {
            let matches = client.search_projects_by_person(&userid)?;
            let text = with_header(
                &format!("login: {userid}"),
                render_project_matches(&userid, &matches),
            );
            let payload = json!({
                "login": userid,
                "projects": matches.iter().map(project_match_json).collect::<Vec<_>>(),
            });
            Ok((payload, text))
        }
        RemoteCommand::SearchPackagesByPerson { userid } => {
            let matches = client.search_packages_by_person(&userid)?;
            let text = with_header(
                &format!("login: {userid}"),
                render_package_matches(&userid, &matches),
            );
            let payload = json!({
                "login": userid,
                "packages": matches.iter().map(package_match_json).collect::<Vec<_>>(),
            });
            Ok((payload, text))
        }
        RemoteCommand::CountScmsyncProjects { url_prefix } => {
            let count = client.count_scmsync_projects(&url_prefix)?;
            let text = with_header(
                &format!("url-prefix: {url_prefix}"),
                format!("count: {count}"),
            );
            let payload = json!({
                "url_prefix": url_prefix,
                "count": count,
            });
            Ok((payload, text))
        }
        RemoteCommand::ListScmsyncProjects {
            url_prefix,
            limit,
            offset,
        } => {
            let list = client.list_scmsync_projects(&url_prefix, limit, offset)?;
            let payload = json!({
                "url_prefix": url_prefix,
                "limit": limit,
                "offset": offset,
                "matches": list.matches,
                "truncated": list.truncated(),
                "projects": list.projects,
            });
            Ok((
                payload,
                with_header(
                    &format!("url-prefix: {url_prefix}"),
                    render_scmsync_projects(&url_prefix, &list),
                ),
            ))
        }
        RemoteCommand::Owners {
            project,
            package,
            verbose,
        } => {
            let owners = client.owners(&project, &package)?;
            let payload = json!({
                "project": project,
                "package": package,
                "owners": owners.iter().map(owner_json).collect::<Vec<_>>(),
            });
            Ok((
                payload,
                with_header(
                    &format!("project: {project} package: {package}"),
                    render_owners(&owners, verbose),
                ),
            ))
        }
        RemoteCommand::OwnersForBinary { binary, verbose } => {
            let owners = client.owners_for_binary(&binary)?;
            let payload = json!({
                "binary": binary,
                "owners": owners.iter().map(owner_json).collect::<Vec<_>>(),
            });
            Ok((
                payload,
                with_header(
                    &format!("binary: {binary}"),
                    render_owners(&owners, verbose),
                ),
            ))
        }
        RemoteCommand::OwnersForPackage { package, verbose } => {
            let owners = client.owners_for_package(&package)?;
            let payload = json!({
                "package": package,
                "owners": owners.iter().map(owner_json).collect::<Vec<_>>(),
            });
            Ok((
                payload,
                with_header(
                    &format!("package: {package}"),
                    render_owners(&owners, verbose),
                ),
            ))
        }
        RemoteCommand::Maintainers { project, package } => {
            let maintainers = client.maintainers(&project, &package)?;
            Ok(maintainers_result(&project, &package, maintainers))
        }
        RemoteCommand::MaintainersUnion { project, package } => maintainers_union(
            &http, &client, debug, instance, &instances, &project, &package,
        ),
        RemoteCommand::Whois { login } => {
            let login = resolve_whois_login(&login, client.credentials())?;
            let person = client.whois(&login)?;
            let payload = person_json(&person);
            Ok((payload, render_person(&person)))
        }
        RemoteCommand::GroupMembers { group } => {
            let members = client.group_members(&group)?;
            Ok(group_members_result(&group, &members))
        }
        RemoteCommand::LinkTarget { project, package } => {
            let target = client.link_target(&project, &package)?;
            Ok(link_target_result(&project, &package, &target))
        }
        RemoteCommand::ExpandLink {
            project,
            package,
            rev,
        } => {
            let rev = rev.as_deref().map(RevisionSpec::parse).transpose()?;
            let expanded = client.expand_link(&project, &package, rev.as_ref())?;
            Ok(expand_link_result(
                &project,
                &package,
                rev.as_ref(),
                &expanded,
            ))
        }
        RemoteCommand::ProjectDiff {
            old,
            new,
            include,
            exclude,
            annotate_requests,
        } => {
            let include_refs: Vec<&str> = include.iter().map(String::as_str).collect();
            let exclude_refs: Vec<&str> = exclude.iter().map(String::as_str).collect();
            let packages =
                client.project_diff(&old, &new, &include_refs, &exclude_refs, annotate_requests)?;
            let payload = json!({
                "old": old,
                "new": new,
                "include": include,
                "exclude": exclude,
                "annotate_requests": annotate_requests,
                "packages": packages.iter().map(package_diff_json).collect::<Vec<_>>(),
            });
            let text = render_project_diff(&packages);
            // Content stays verbatim; only the synthetic empty line
            // carries the header (design rule 1).
            let text = if packages.is_empty() {
                with_header(&format!("old: {old} new: {new}"), text)
            } else {
                text
            };
            Ok((payload, text))
        }
        RemoteCommand::DevelProject {
            package,
            target_project,
        } => {
            // The library op takes the project explicitly since
            // #77; the CLI defaults it to Factory (issue #174).
            let target = target_project.as_deref().unwrap_or(FACTORY_PROJECT);
            let devel = client.devel_project(target, &package)?;
            Ok(devel_project_result(target, &package, devel))
        }
        RemoteCommand::Versions { package } => {
            let versions = client.package_versions(&package)?;
            Ok(versions_result(&package, versions))
        }
        RemoteCommand::DiffPackages {
            old_project,
            old_package,
            new_project,
            new_package,
        } => {
            let files =
                client.diff_packages(&old_project, &old_package, &new_project, &new_package)?;
            let payload = json!({
                "old_project": old_project,
                "old_package": old_package,
                "new_project": new_project,
                "new_package": new_package,
                "files": files.iter().map(file_patch_json).collect::<Vec<_>>(),
            });
            let text = render_diff_packages(&files);
            // Content stays verbatim; only the synthetic empty line
            // carries the header (design rule 1).
            let text = if files.is_empty() {
                with_header(
                    &format!("old: {old_project}/{old_package} new: {new_project}/{new_package}"),
                    text,
                )
            } else {
                text
            };
            Ok((payload, text))
        }
        RemoteCommand::RepoAdd {
            project,
            name,
            arch,
            path,
            disable_publish,
        } => {
            let paths = parse_repo_paths(&path)?;
            let repository = Repository {
                name: name.clone(),
                arch: arch.clone(),
                paths,
                rebuild: None,
                block: None,
                linkedbuild: None,
                downloads: vec![],
                release_targets: vec![],
                hostsystem: vec![],
            };
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            let changed =
                client.add_repository(&project, &repository, disable_publish, &dry_run)?;
            let payload = json!({
                "project": project,
                "repository": repository_json(&repository),
                "disable_publish": disable_publish,
                "changed": changed,
            });
            let result_line = repo_add_result_line(
                &name,
                &project,
                &arch,
                &repository.paths,
                disable_publish,
                dry_run.enabled(),
            );
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(mutation_result(
                payload,
                format!("project: {project} repository: {name}"),
                result_line,
                dry_run.enabled(),
                plan,
            ))
        }
        RemoteCommand::RepoRemove { project, name } => {
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            let changed = client.remove_repository(&project, &name, &dry_run)?;
            let payload = json!({
                "project": project,
                "repository": name,
                "changed": changed,
            });
            let result_line = if dry_run.enabled() {
                format!("dry-run: would remove repository {name} from project {project}")
            } else if changed {
                format!("removed repository {name} from project {project}")
            } else {
                format!("repository {name} not present in project {project}")
            };
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(mutation_result(
                payload,
                format!("project: {project} repository: {name}"),
                result_line,
                dry_run.enabled(),
                plan,
            ))
        }
        RemoteCommand::RepoDisable {
            project,
            package,
            name,
            force,
        } => {
            let bypass = DevelGuardBypass::from_flag(force);
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            let changed =
                client.disable_package_repository(&project, &package, &name, &dry_run, bypass)?;
            let payload = json!({
                "project": project,
                "package": package,
                "repository": name,
                "changed": changed,
            });
            let result_line = if dry_run.enabled() {
                format!("dry-run: would disable repository {name} for package {project}/{package}")
            } else if changed {
                format!("disabled repository {name} for package {project}/{package}")
            } else {
                format!("repository {name} already disabled for package {project}/{package}")
            };
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(mutation_result(
                payload,
                format!("project: {project} package: {package} repository: {name}"),
                result_line,
                dry_run.enabled(),
                plan,
            ))
        }
        RemoteCommand::RepoEnable {
            project,
            package,
            name,
            force,
        } => {
            let bypass = DevelGuardBypass::from_flag(force);
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            let changed =
                client.enable_package_repository(&project, &package, &name, &dry_run, bypass)?;
            let payload = json!({
                "project": project,
                "package": package,
                "repository": name,
                "changed": changed,
            });
            let result_line = if dry_run.enabled() {
                format!("dry-run: would enable repository {name} for package {project}/{package}")
            } else if changed {
                format!("enabled repository {name} for package {project}/{package}")
            } else {
                format!("repository {name} already enabled for package {project}/{package}")
            };
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(mutation_result(
                payload,
                format!("project: {project} package: {package} repository: {name}"),
                result_line,
                dry_run.enabled(),
                plan,
            ))
        }
        RemoteCommand::UploadFile {
            project,
            package,
            file,
            from,
            binary,
            force,
        } => {
            let bypass = DevelGuardBypass::from_flag(force);
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            let rev = if binary {
                let bytes = read_local_file_bytes(&from)?;
                client.upload_file_bytes(&project, &package, &file, &bytes, &dry_run, bypass)?
            } else {
                let content = read_local_file_text(&from)?;
                client.upload_file(&project, &package, &file, &content, &dry_run, bypass)?
            };
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(upload_file_result(
                &project,
                &package,
                &file,
                rev,
                dry_run.enabled(),
                plan,
            ))
        }
        RemoteCommand::CreateProject {
            project,
            title,
            description,
        } => {
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            client.create_project(&project, &title, &description, &dry_run)?;
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(create_project_result(
                &project,
                &title,
                &description,
                dry_run.enabled(),
                plan,
            ))
        }
        RemoteCommand::CreatePackage {
            project,
            package,
            title,
            description,
            scmsync,
            force,
        } => {
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            let options = CreatePackageOptions {
                scmsync: scmsync.clone(),
                force,
            };
            if scmsync.is_some() || force {
                client.create_package_with_options(
                    &project,
                    &package,
                    &title,
                    &description,
                    &options,
                    &dry_run,
                )?;
            } else {
                client.create_package(&project, &package, &title, &description, &dry_run)?;
            }
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(create_package_result(
                &project,
                &package,
                &title,
                &description,
                &options,
                dry_run.enabled(),
                plan,
            ))
        }
        RemoteCommand::CreateToken {
            operation,
            project,
            package,
            description,
            scm_token,
        } => {
            let scm_token = {
                let env = snapshot_env(&[SCM_TOKEN_VAR, SCM_TOKEN_FILE_VAR])?;
                effective_scm_token(
                    scm_token,
                    &|name| env.get(name).cloned(),
                    &read_secret_file_production,
                )?
            };
            let options = CreateTokenOptions {
                operation,
                project,
                package,
                description: description.filter(|d| !d.is_empty()),
                scm_token,
            };
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            let created = client.create_token(&options, &dry_run)?;
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(create_token_result(
                &options,
                created.as_ref(),
                dry_run.enabled(),
                plan,
            ))
        }
        RemoteCommand::ListTokens => {
            let tokens = client.list_tokens()?;
            Ok(list_tokens_result(tokens))
        }
        RemoteCommand::DeleteToken { id } => {
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            client.delete_token(id, &dry_run)?;
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(delete_token_result(id, dry_run.enabled(), plan))
        }
        RemoteCommand::DeletePackage {
            project,
            package,
            force,
            message,
        } => {
            let options = DeletePackageOptions {
                force,
                message: message.clone(),
            };
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            client.delete_package(&project, &package, &options, &dry_run)?;
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(delete_package_result(
                &project,
                &package,
                &options,
                dry_run.enabled(),
                plan,
            ))
        }
        RemoteCommand::DeleteLink { project, package } => {
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            client.delete_link(&project, &package, &dry_run)?;
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(delete_link_result(
                &project,
                &package,
                dry_run.enabled(),
                plan,
            ))
        }
        RemoteCommand::DeleteFile {
            project,
            package,
            file,
            force,
        } => {
            let bypass = DevelGuardBypass::from_flag(force);
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            client.delete_file(&project, &package, &file, &dry_run, bypass)?;
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(delete_file_result(
                &project,
                &package,
                &file,
                dry_run.enabled(),
                plan,
            ))
        }
        RemoteCommand::DeleteProject {
            project,
            recursive,
            force,
            comment,
        } => {
            let options = DeleteProjectOptions {
                recursive,
                force,
                comment: comment.clone(),
            };
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            client.delete_project(&project, &options, &dry_run)?;
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(delete_project_result(
                &project,
                &options,
                dry_run.enabled(),
                plan,
            ))
        }
        RemoteCommand::UndeletePackage {
            project,
            package,
            force,
        } => {
            let bypass = DevelGuardBypass::from_flag(force);
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            client.undelete_package(&project, &package, &dry_run, bypass)?;
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(undelete_package_result(
                &project,
                &package,
                dry_run.enabled(),
                plan,
            ))
        }
        RemoteCommand::UndeleteProject { project } => {
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            client.undelete_project(&project, &dry_run)?;
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(undelete_project_result(&project, dry_run.enabled(), plan))
        }
        RemoteCommand::AggregatePackage {
            source_project,
            source_package,
            target_project,
            target_package,
            repository_map,
            no_sources,
            disable_publish,
        } => {
            let mappings = parse_repository_map(&repository_map)?;
            let options = AggregateOptions {
                repository_map: mappings,
                no_sources,
                disable_publish,
            };
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            client.aggregate_package(
                &source_project,
                &source_package,
                &target_project,
                &target_package,
                &options,
                &dry_run,
            )?;
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(aggregate_package_result(
                &source_project,
                &source_package,
                &target_project,
                &target_package,
                &options,
                dry_run.enabled(),
                plan,
            ))
        }
        RemoteCommand::ReleasePackage {
            project,
            package,
            repository,
            arch,
            target_project,
            target_repository,
            set_release,
            no_delay,
        } => {
            let options = ReleaseOptions {
                repository,
                architecture: arch,
                target_project,
                target_repository,
                set_release,
                no_delay,
            };
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            client.release_package(&project, &package, &options, &dry_run)?;
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(release_package_result(
                &project,
                &package,
                &options,
                dry_run.enabled(),
                plan,
            ))
        }
        RemoteCommand::ReleaseProject {
            project,
            repository,
            arch,
            target_project,
            target_repository,
            set_release,
            no_delay,
        } => {
            let options = ReleaseOptions {
                repository,
                architecture: arch,
                target_project,
                target_repository,
                set_release,
                no_delay,
            };
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            client.release_project(&project, &options, &dry_run)?;
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(release_project_result(
                &project,
                &options,
                dry_run.enabled(),
                plan,
            ))
        }
        RemoteCommand::Lock {
            project,
            package,
            message,
        } => {
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            client.lock(&project, package.as_deref(), message.as_deref(), &dry_run)?;
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(lock_result(
                &project,
                package.as_deref(),
                message.as_deref(),
                dry_run.enabled(),
                plan,
            ))
        }
        RemoteCommand::Unlock {
            project,
            package,
            message,
        } => {
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            client.unlock(&project, package.as_deref(), &message, &dry_run)?;
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(unlock_result(
                &project,
                package.as_deref(),
                &message,
                dry_run.enabled(),
                plan,
            ))
        }
        RemoteCommand::AddChannels {
            project,
            package,
            enable_all,
            skip_disabled,
        } => {
            let options = AddChannelsOptions {
                enable_all,
                skip_disabled,
            };
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            client.add_channels(&project, package.as_deref(), &options, &dry_run)?;
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(add_channels_result(
                &project,
                package.as_deref(),
                &options,
                dry_run.enabled(),
                plan,
            ))
        }
        RemoteCommand::AddContainers {
            project,
            package,
            extend_package_names,
        } => {
            let options = AddContainersOptions {
                extend_package_names,
            };
            let dry_run = DryRun::new(!live).with_debug(debug.clone());
            client.add_containers(&project, &package, &options, &dry_run)?;
            let plan = if dry_run.enabled() {
                Some(dry_run.plan())
            } else {
                None
            };
            Ok(add_containers_result(
                &project,
                &package,
                &options,
                dry_run.enabled(),
                plan,
            ))
        }
    }
}

/// The union lookup for one package: the OBS maintainers and the
/// git `_maintainership.json` entry for the package, merged. The
/// git side is read only when the package syncs from a repo, so
/// an OBS-native package never needs a Gitea token.
fn maintainers_union(
    http: &dyn HttpClient,
    client: &ObsClient,
    debug: &Debug,
    instance: Option<&str>,
    instances: &[(String, String)],
    project: &str,
    package: &str,
) -> Result<(Value, String), GeectlError> {
    let owners = client.owners(project, package)?;
    let obs = obs_maintainers_with_scope(&owners, package);
    let meta = client.package_meta(project, package)?;
    // The public meta omits `<scmsync>`, so the scmsync URL comes
    // from the meta-or-obsinfo detection, which also carries the
    // obsinfo body the repo resolution reads the project repo from.
    let scmsync = client.package_scmsync_with_obsinfo(meta.scmsync, project, package)?;
    let git = git_maintainers_for_package(http, debug, instance, instances, package, scmsync)?;
    let merged = union_maintainers(obs, git.names);
    Ok(maintainers_union_result(
        project,
        package,
        git.repo.as_deref(),
        git.status,
        merged,
    ))
}

/// The git side of a union lookup: the `owner/repo` the package
/// syncs from, when it syncs from anywhere, and what the git
/// index holds for the package.
struct GitMaintainers {
    repo: Option<String>,
    status: &'static str,
    names: Vec<String>,
}

/// The repo holding a package's `_maintainership.json`: the
/// obsinfo `projectscmsync` when the project syncs from one repo,
/// else the package's own scmsync URL. The file is a
/// project-level index — one file listing every package — so a
/// project-synced package's maintainers live in the project repo,
/// not in the package's own repo (which holds only its sources).
/// `None` when the package syncs from nowhere.
fn maintainership_repo_url(scmsync: Option<(String, Option<String>)>) -> Option<String> {
    let (url, body) = scmsync?;
    let project_repo = body.as_deref().and_then(parse_obsinfo_project_scmsync);
    Some(project_repo.unwrap_or(url))
}

/// Read the git side of a union lookup: the `_maintainership.json`
/// entry for the package in the repo holding its maintainership
/// (see `maintainership_repo_url`). A package with no scmsync URL
/// has no git side. A repo without the file reads as `no-file` —
/// the read 404s the same way when the repo itself is absent —
/// and a file without an entry for the package reads as
/// `no-entry`: both contribute nothing, and the status says
/// which. A malformed file stays an error.
fn git_maintainers_for_package(
    http: &dyn HttpClient,
    debug: &Debug,
    instance: Option<&str>,
    instances: &[(String, String)],
    package: &str,
    scmsync: Option<(String, Option<String>)>,
) -> Result<GitMaintainers, GeectlError> {
    let Some(repo_url) = maintainership_repo_url(scmsync) else {
        return Ok(GitMaintainers {
            repo: None,
            status: "no-scmsync",
            names: Vec::new(),
        });
    };
    let (gitea, parsed) = gitea_client_for_scmsync(http, debug, &repo_url, instance, instances)?;
    let repo = format!("{}/{}", parsed.owner, parsed.repo);
    match gitea.maintainership(&parsed.owner, &parsed.repo) {
        Ok(ship) => match ship.package_maintainers(package) {
            Ok(names) => Ok(GitMaintainers {
                repo: Some(repo),
                status: "ok",
                names,
            }),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(GitMaintainers {
                repo: Some(repo),
                status: "no-entry",
                names: Vec::new(),
            }),
            Err(err) => Err(err),
        },
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(GitMaintainers {
            repo: Some(repo),
            status: "no-file",
            names: Vec::new(),
        }),
        Err(err) => Err(err),
    }
}

/// A Gitea client for the host a scmsync URL names, with the
/// token resolved for that host: with `--instance`, strictly the
/// flagged alias's token; without it, the alias whose URL
/// matches the host, else the plain token for the configured
/// default URL (see `GiteaClient::with_base_resolved`). The
/// parsed URL comes back with the client, so the caller reads
/// the repo the URL names without parsing it twice.
fn gitea_client_for_scmsync<'a>(
    http: &'a dyn HttpClient,
    debug: &Debug,
    scmsync: &str,
    instance: Option<&str>,
    instances: &[(String, String)],
) -> Result<(GiteaClient<'a>, ScmsyncUrl), GeectlError> {
    let parsed = parse_scmsync_url(scmsync)?;
    // The parse already refused any scheme but https (or http
    // for a test instance), so the raw URL's scheme is one of
    // those, with an optional `git+` prefix.
    let scheme = scmsync
        .strip_prefix("git+")
        .unwrap_or(scmsync)
        .split("://")
        .next()
        .filter(|scheme| *scheme == "https" || *scheme == "http")
        .ok_or_else(|| {
            GeectlError::new(
                ErrorKind::InvalidInput,
                format!("invalid scmsync URL {scmsync:?}: no https/http scheme"),
            )
        })?;
    let base = format!("{scheme}://{}", parsed.authority);
    let client = match instance {
        Some(alias) => {
            let credentials = EnvGiteaAuth::credentials_for_instance(alias, instances)?;
            GiteaClient::with_base(http, &base, credentials)?
        }
        None => {
            let path = config::config_path()?;
            let file_config = config::load_config_at(&path)?;
            let default_url = config::gitea_base_url(&file_config)?;
            let mut names: Vec<String> = vec![
                GITEA_TOKEN_VAR.to_string(),
                GITEA_TOKEN_FILE_VAR.to_string(),
            ];
            if let Some(alias) = alias_for_url(&base, instances)? {
                let (token_var, token_file_var) = gitea_alias_vars(alias);
                names.push(token_var);
                names.push(token_file_var);
            }
            let refs: Vec<&str> = names.iter().map(String::as_str).collect();
            let env = snapshot_env(&refs)?;
            GiteaClient::with_base_resolved(
                http,
                &base,
                &default_url,
                instances,
                &|name| env.get(name).cloned(),
                &read_secret_file_production,
            )?
        }
    };
    Ok((client.with_debug(debug.clone()), parsed))
}

/// The OBS base URL and the config file's `[instances]` table, for
/// credential resolution (see [`auth::resolve_obs_for_url`]).
/// Credentials are NOT resolved here: they resolve per command in
/// `run_remote` (see `docs/cli.md` for which commands those are).
/// That resolution distinguishes absent from misconfigured: absent
/// credentials resolve to none — a dry-run plan proceeds without
/// them, and only an operation that needs credentials fails closed —
/// while a half-configured pair is a configuration error at
/// resolution.
/// Here the dry-run mutations need none either, but the library proves
/// it (its dry-run guard runs before the credentials check), so nothing
/// is swallowed.
pub(crate) fn obs_endpoint(
    instance: Option<&str>,
) -> Result<(String, Vec<(String, String)>), GeectlError> {
    let path = config::config_path()?;
    let file_config = config::load_config_at(&path)?;
    Ok((
        config::obs_base_url(instance, &file_config)?,
        file_config.instances,
    ))
}

// ---------------------------------------------------------------------
// Per-command result builders: pure functions of the typed values, so
// every command's payload and text are unit-testable without a server.
// ---------------------------------------------------------------------

/// The `repo-add` result line: the repository and project, plus the
/// arch list and the rebuild-source paths — the repository's
/// definition, so the text carries the definition from the payload.
/// An empty arch or paths segment is omitted; with both empty the
/// definition parenthetical is omitted. The CLI requires a non-empty
/// arch and paths, so the omission is defensive rendering.
/// `disable_publish` is a
/// boolean, not an identifier: it reads as `(publish disabled)` on
/// the live line when set, the dry-run plan names it when set, and
/// the JSON payload carries it. `changed` needs no line: a live add
/// always changes the meta, and dry-run always reads "would add".
fn repo_add_result_line(
    name: &str,
    project: &str,
    arch: &[String],
    paths: &[(String, String)],
    disable_publish: bool,
    dry_run: bool,
) -> String {
    let mut segments = Vec::new();
    let arch = arch.join(", ");
    if !arch.is_empty() {
        segments.push(format!("arch: {arch}"));
    }
    let paths = paths
        .iter()
        .map(|(project, repository)| format!("{project}/{repository}"))
        .collect::<Vec<_>>()
        .join(", ");
    if !paths.is_empty() {
        segments.push(format!("paths: {paths}"));
    }
    let definition = if segments.is_empty() {
        String::new()
    } else {
        format!(" ({})", segments.join("; "))
    };
    let suffix = if disable_publish && !dry_run {
        " (publish disabled)"
    } else {
        ""
    };
    if dry_run {
        format!("dry-run: would add repository {name} to project {project}{definition}")
    } else {
        format!("added repository {name} to project {project}{definition}{suffix}")
    }
}

/// Prepend the one-line coordinate header to a text rendering
/// (design rule 1): `header` first, then the body unchanged.
fn with_header(header: &str, text: String) -> String {
    format!("{header}\n{text}")
}

fn cat_result(
    project: &str,
    package: &str,
    file: &str,
    rev: Option<RevisionSpec>,
    content: String,
) -> (Value, String) {
    let payload = json!({
        "project": project,
        "package": package,
        "file": file,
        "rev": match &rev {
            None => Value::Null,
            Some(RevisionSpec::Rev(n)) => json!(n),
            Some(RevisionSpec::Md5(md5)) => json!(md5),
            Some(RevisionSpec::Sha(sha)) => json!(sha),
        },
        "content": content.clone(),
    });
    // Content commands render verbatim: the text IS the file.
    (payload, content)
}

/// The `download` result: the payload carries the coordinates, the
/// revision (the normalized spec string — a number or an md5 — or
/// null for latest), the written path, and the byte count; the text
/// carries the coordinate header and the confirmation line. The
/// bytes themselves ride neither rendering: the file is the output.
fn download_result(
    project: &str,
    package: &str,
    file: &str,
    rev: Option<&RevisionSpec>,
    output: &Path,
    bytes: u64,
) -> (Value, String) {
    let payload = json!({
        "project": project,
        "package": package,
        "file": file,
        "rev": rev.map(|spec| spec.to_string()),
        "path": output.to_string_lossy(),
        "size_bytes": bytes,
    });
    (
        payload,
        with_header(
            &format!("project: {project} package: {package} file: {file}"),
            format!("downloaded {file} ({bytes} bytes) to {}", output.display()),
        ),
    )
}

/// Read a local file as text for upload. A missing file, or a file
/// that is not valid UTF-8, is an input error naming the path: the
/// text upload takes text, and the bytes upload takes `--binary`.
fn read_local_file_text(path: &PathBuf) -> Result<String, GeectlError> {
    std::fs::read_to_string(path).map_err(|e| {
        GeectlError::new(
            ErrorKind::InvalidInput,
            format!("cannot read {}: {e}", path.display()),
        )
    })
}

/// Read a local file as bytes for a binary upload. A missing file is
/// an input error naming the path.
fn read_local_file_bytes(path: &PathBuf) -> Result<Vec<u8>, GeectlError> {
    std::fs::read(path).map_err(|e| {
        GeectlError::new(
            ErrorKind::InvalidInput,
            format!("cannot read {}: {e}", path.display()),
        )
    })
}

/// The `upload-file` result: the payload carries the new revision
/// (`null` in dry-run); the text carries it too, in the result line.
fn upload_file_result(
    project: &str,
    package: &str,
    file: &str,
    rev: Option<u64>,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let payload = json!({
        "project": project,
        "package": package,
        "file": file,
        "rev": rev,
    });
    let result_line = if dry_run {
        format!("dry-run: would upload file {file} to project {project} package {package}")
    } else {
        match rev {
            Some(rev) => format!(
                "uploaded file {file} to project {project} package {package} (revision {rev})"
            ),
            None => format!("uploaded file {file} to project {project} package {package}"),
        }
    };
    mutation_result(
        payload,
        format!("project: {project} package: {package} file: {file}"),
        result_line,
        dry_run,
        plan,
    )
}

/// The `create-project` result: the payload carries the title and
/// the description; the text carries the title and leaves the
/// description to the payload (long free text).
fn create_project_result(
    project: &str,
    title: &str,
    description: &str,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let payload = json!({
        "project": project,
        "title": title,
        "description": description,
    });
    let result_line = if dry_run {
        format!("dry-run: would create project {project} (title: {title})")
    } else {
        format!("created project {project} (title: {title})")
    };
    mutation_result(
        payload,
        format!("project: {project}"),
        result_line,
        dry_run,
        plan,
    )
}

/// The `create-package` result: the payload carries the title,
/// the description, the scmsync, and `force`; the text carries the
/// title and the scmsync and leaves the description to the payload
/// (long free text) and `force` to the dry-run plan (a boolean).
fn create_package_result(
    project: &str,
    package: &str,
    title: &str,
    description: &str,
    options: &CreatePackageOptions,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let payload = json!({
        "project": project,
        "package": package,
        "title": title,
        "description": description,
        "scmsync": options.scmsync,
        "force": options.force,
    });
    let definition = match &options.scmsync {
        Some(scmsync) => format!(" (title: {title}; scmsync: {scmsync})"),
        None => format!(" (title: {title})"),
    };
    let result_line = if dry_run {
        format!("dry-run: would create package {package} in project {project}{definition}")
    } else {
        format!("created package {package} in project {project}{definition}")
    };
    mutation_result(
        payload,
        format!("project: {project} package: {package}"),
        result_line,
        dry_run,
        plan,
    )
}

/// The effective SCM token for a token creation: the `--scm-token`
/// flag wins over the environment; without the flag,
/// `GEECTL_SCM_TOKEN` (or `GEECTL_SCM_TOKEN_FILE`) supplies it.
/// Both environment sources set is a configuration error (see
/// [`resolve_scm_token`]); the flag is never combined with them, it
/// replaces them.
fn effective_scm_token(
    flag: Option<String>,
    vars: VarLookup<'_>,
    read_file: FileReader<'_>,
) -> Result<Option<String>, GeectlError> {
    match flag {
        Some(flag) => Ok(Some(flag)),
        None => resolve_scm_token(vars, read_file),
    }
}

/// The `create-token` result: the payload carries the operation,
/// the scope, and the description, plus the id and the secret of the
/// token just created; the text carries the id and the secret too —
/// the secret is printed once, at creation, and never shown again.
/// In dry-run there is no token yet, so the payload carries no id
/// and no secret. The description rides the payload only: the text
/// leaves it out (free text — the dry-run plan names it).
fn create_token_result(
    options: &CreateTokenOptions,
    created: Option<&CreatedToken>,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let payload = json!({
        "operation": options.operation.as_str(),
        "project": options.project,
        "package": options.package,
        "description": options.description,
        "id": created.map(|created| created.id),
        "token": created.map(|created| created.token.as_str()),
    });
    let scope = match (&options.project, &options.package) {
        (Some(project), Some(package)) => format!(" for package {package} in project {project}"),
        _ => String::new(),
    };
    let (result_line, secret_line) = match created {
        Some(created) => (
            format!(
                "created {} token {}{scope}",
                options.operation.as_str(),
                created.id,
            ),
            Some(format!("token: {}", created.token)),
        ),
        None => (
            format!(
                "dry-run: would create {} token{scope}",
                options.operation.as_str(),
            ),
            None,
        ),
    };
    let header = match (&options.project, &options.package) {
        (Some(project), Some(package)) => format!(
            "operation: {} project: {project} package: {package}",
            options.operation.as_str(),
        ),
        _ => format!("operation: {}", options.operation.as_str()),
    };
    let (payload, mut text) = mutation_result(payload, header, result_line, dry_run, plan);
    if let Some(secret_line) = secret_line {
        text.push('\n');
        text.push_str(&secret_line);
    }
    (payload, text)
}

/// The `list-tokens` result: the payload carries the tokens; the
/// text renders them as a table, or `no tokens`. The secret rides
/// both: listing is how a token is recovered, like `osc token`.
fn list_tokens_result(tokens: Vec<TokenEntry>) -> (Value, String) {
    let payload = json!({
        "tokens": tokens.iter().map(token_entry_json).collect::<Vec<_>>(),
    });
    (payload, render_token_entries(&tokens))
}

fn token_entry_json(entry: &TokenEntry) -> Value {
    json!({
        "id": entry.id,
        "token": entry.token,
        "kind": entry.kind,
        "description": entry.description,
        "enabled": entry.enabled,
        "triggered_at": entry.triggered_at,
        "project": entry.project,
        "package": entry.package,
    })
}

/// The tokens as a table. An empty list reads `no tokens`, not an
/// empty table.
fn render_token_entries(tokens: &[TokenEntry]) -> String {
    if tokens.is_empty() {
        return "no tokens".to_string();
    }
    let rows: Vec<Vec<String>> = tokens
        .iter()
        .map(|entry| {
            vec![
                entry.id.to_string(),
                entry.token.clone(),
                entry.kind.clone(),
                entry.description.clone().unwrap_or_default(),
                entry.enabled.to_string(),
                entry.triggered_at.clone().unwrap_or_default(),
                entry.project.clone().unwrap_or_default(),
                entry.package.clone().unwrap_or_default(),
            ]
        })
        .collect();
    render_table(
        &[
            "ID",
            "TOKEN",
            "KIND",
            "DESCRIPTION",
            "ENABLED",
            "TRIGGERED AT",
            "PROJECT",
            "PACKAGE",
        ],
        &rows,
    )
}

/// The `delete-token` result: the payload carries the id; the text
/// states the deletion, or the dry-run plan.
fn delete_token_result(id: u64, dry_run: bool, plan: Option<Vec<String>>) -> (Value, String) {
    let payload = json!({
        "id": id,
    });
    let result_line = if dry_run {
        format!("dry-run: would delete token {id}")
    } else {
        format!("deleted token {id}")
    };
    mutation_result(payload, format!("token: {id}"), result_line, dry_run, plan)
}

/// The `delete-package` result: the payload carries `force` and the
/// message; the text carries the force too, in the result line —
/// the dry-run plan names the force and a truncated message. The
/// message is long free text, so the result line leaves it out and
/// it rides the payload only, like the delete-project comment.
fn delete_package_result(
    project: &str,
    package: &str,
    options: &DeletePackageOptions,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let payload = json!({
        "project": project,
        "package": package,
        "force": options.force,
        "message": options.message,
    });
    let suffix = if options.force { " (force)" } else { "" };
    let result_line = if dry_run {
        format!("dry-run: would delete package {package} from project {project}{suffix}")
    } else {
        format!("deleted package {package} from project {project}{suffix}")
    };
    mutation_result(
        payload,
        format!("project: {project} package: {package}"),
        result_line,
        dry_run,
        plan,
    )
}

/// The `delete-link` result: the payload carries the coordinates;
/// the text states the deletion, or the dry-run plan.
fn delete_link_result(
    project: &str,
    package: &str,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let payload = json!({
        "project": project,
        "package": package,
    });
    let result_line = if dry_run {
        format!("dry-run: would delete link of package {package} from project {project}")
    } else {
        format!("deleted link of package {package} from project {project}")
    };
    mutation_result(
        payload,
        format!("project: {project} package: {package}"),
        result_line,
        dry_run,
        plan,
    )
}

/// The `delete-file` result: the payload carries the coordinates;
/// the text states the deletion, or the dry-run plan.
fn delete_file_result(
    project: &str,
    package: &str,
    file: &str,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let payload = json!({
        "project": project,
        "package": package,
        "file": file,
    });
    let result_line = if dry_run {
        format!("dry-run: would delete file {file} from package {package} in project {project}")
    } else {
        format!("deleted file {file} from package {package} in project {project}")
    };
    mutation_result(
        payload,
        format!("project: {project} package: {package} file: {file}"),
        result_line,
        dry_run,
        plan,
    )
}

/// A project meta with only the name set: the base the flags
/// merge onto in dry-run, where no server is read.
fn empty_project_meta(project: &str) -> ProjectMeta {
    ProjectMeta {
        name: project.to_string(),
        title: None,
        description: None,
        url: None,
        scmsync: None,
        devel: None,
        persons: vec![],
        groups: vec![],
        repositories: vec![],
    }
}

/// A package meta with only the name and project set: the base the
/// flags merge onto in dry-run, where no server is read.
fn empty_package_meta(project: &str, package: &str) -> PackageMeta {
    PackageMeta {
        name: package.to_string(),
        project: project.to_string(),
        title: None,
        description: None,
        url: None,
        scmsync: None,
        releasename: None,
        devel: None,
        persons: vec![],
        groups: vec![],
        build: vec![],
    }
}

/// The detail of a meta parse error without the server-response
/// prefix it was written for: a file is not a response, so the
/// file errors name the file and keep only the detail.
fn meta_parse_detail(context: &str) -> &str {
    context
        .strip_prefix("unexpected OBS project meta response: ")
        .or_else(|| context.strip_prefix("unexpected OBS package meta response: "))
        .or_else(|| context.strip_prefix("unexpected OBS meta response: "))
        .or_else(|| context.strip_prefix("unexpected OBS response: "))
        .unwrap_or(context)
}

/// Read a project meta file: the typed JSON `remote project-meta`
/// emits, or — as a legacy format — an OBS XML `<project>`
/// document. The format is sniffed on the first non-whitespace
/// character: `{` is JSON, anything else is XML. A missing or
/// unreadable file, or a file that is neither, is an input error
/// naming the file.
pub(crate) fn read_project_meta_file(path: &PathBuf) -> Result<ProjectMeta, GeectlError> {
    let text = read_local_file_text(path)?;
    if text.trim_start().starts_with('{') {
        // A package document names its project: the typed parse
        // would reject it on the unknown "project" field, which reads
        // as a malformed project file — name the kind mismatch.
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&text) {
            if obj.contains_key("project") {
                return Err(GeectlError::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "cannot parse meta file {}: the file holds package meta, not project meta",
                        path.display()
                    ),
                ));
            }
        }
        return project_meta_from_json(&text).map_err(|err| {
            GeectlError::new(
                ErrorKind::InvalidInput,
                format!("cannot parse meta file {}: {}", path.display(), err.context),
            )
        });
    }
    let meta = parse_project_meta(&text).map_err(|err| {
        GeectlError::new(
            ErrorKind::InvalidInput,
            format!(
                "cannot parse meta file {}: {}",
                path.display(),
                meta_parse_detail(&err.context),
            ),
        )
    })?;
    // The parse reads roles leniently, as for a server response:
    // a role-less element is skipped there, so the file check runs
    // here, on the file text, and names the file.
    validate_meta_file_roles(&text).map_err(|err| {
        GeectlError::new(
            ErrorKind::InvalidInput,
            format!("cannot parse meta file {}: {}", path.display(), err.context),
        )
    })?;
    Ok(meta)
}

/// Read a package meta file: the typed JSON `remote package-meta`
/// emits, or — as a legacy format — an OBS XML `<package>`
/// document. The format is sniffed on the first non-whitespace
/// character: `{` is JSON, anything else is XML. A missing or
/// unreadable file, or a file that is neither, is an input error
/// naming the file.
pub(crate) fn read_package_meta_file(path: &PathBuf) -> Result<PackageMeta, GeectlError> {
    let text = read_local_file_text(path)?;
    if text.trim_start().starts_with('{') {
        // A project document carries repositories: the typed parse
        // would fail it on the missing "project" field, which reads
        // as a malformed package file — name the kind mismatch.
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&text) {
            if obj.contains_key("repositories") {
                return Err(GeectlError::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "cannot parse meta file {}: the file holds project meta, not package meta",
                        path.display()
                    ),
                ));
            }
        }
        return package_meta_from_json(&text).map_err(|err| {
            GeectlError::new(
                ErrorKind::InvalidInput,
                format!("cannot parse meta file {}: {}", path.display(), err.context),
            )
        });
    }
    let meta = parse_package_meta(&text).map_err(|err| {
        GeectlError::new(
            ErrorKind::InvalidInput,
            format!(
                "cannot parse meta file {}: {}",
                path.display(),
                meta_parse_detail(&err.context),
            ),
        )
    })?;
    // The parse reads roles leniently, as for a server response:
    // a role-less element is skipped there, so the file check runs
    // here, on the file text, and names the file.
    validate_meta_file_roles(&text).map_err(|err| {
        GeectlError::new(
            ErrorKind::InvalidInput,
            format!("cannot parse meta file {}: {}", path.display(), err.context),
        )
    })?;
    Ok(meta)
}

// ---------------------------------------------------------------------
// Typed-JSON meta documents: the shape `remote project-meta` /
// `remote package-meta` emits, parsed strictly so a get
// round-trips into a whole-file set. Unknown fields are rejected
// — a typo'd field must not silently drop data — and a missing or
// mistyped field is an input error. For optional fields and lists,
// a missing field and an explicit null mean the same thing:
// absent.
// ---------------------------------------------------------------------

fn json_meta_error(message: String) -> GeectlError {
    GeectlError::new(ErrorKind::InvalidInput, message)
}

fn json_object<'a>(value: &'a Value, what: &str) -> Result<&'a Map<String, Value>, GeectlError> {
    value
        .as_object()
        .ok_or_else(|| json_meta_error(format!("{what} JSON must be an object")))
}

fn json_check_keys(
    obj: &Map<String, Value>,
    allowed: &[&str],
    what: &str,
) -> Result<(), GeectlError> {
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(json_meta_error(format!(
                "{what} JSON has unknown field {key:?}"
            )));
        }
    }
    Ok(())
}

fn json_required_string(
    obj: &Map<String, Value>,
    field: &str,
    what: &str,
) -> Result<String, GeectlError> {
    // A blank string is a misspelling of absent, not a value: the
    // live write rejects it (names fail `valid_obs_name`, URLs fail
    // the scheme check), so the parse refuses it — otherwise a dry
    // run reports success for a file the live write refuses. The
    // same fail-fast guard as the blank build-flag scopes.
    match obj.get(field) {
        Some(Value::String(value)) if !value.trim().is_empty() => Ok(value.clone()),
        Some(Value::String(_)) => Err(json_meta_error(format!(
            "{what} JSON field {field:?} must not be blank"
        ))),
        Some(_) => Err(json_meta_error(format!(
            "{what} JSON field {field:?} must be a string"
        ))),
        None => Err(json_meta_error(format!(
            "{what} JSON field {field:?} is required"
        ))),
    }
}

fn json_optional_string(
    obj: &Map<String, Value>,
    field: &str,
    what: &str,
) -> Result<Option<String>, GeectlError> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(json_meta_error(format!(
            "{what} JSON field {field:?} must be a string or null"
        ))),
    }
}

/// The optional string field, with a blank value read as
/// absent: the XML side filters blank attributes
/// (`xml_attr_blank`), so a whitespace-only JSON value reads as
/// `None` there too, not as `Some(" ")`.
fn json_optional_non_blank_string(
    obj: &Map<String, Value>,
    field: &str,
    what: &str,
) -> Result<Option<String>, GeectlError> {
    Ok(json_optional_string(obj, field, what)?.filter(|value| !value.trim().is_empty()))
}

fn json_array_field<'a>(
    obj: &'a Map<String, Value>,
    field: &str,
    what: &str,
) -> Result<Option<&'a Vec<Value>>, GeectlError> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => Ok(Some(items)),
        Some(_) => Err(json_meta_error(format!(
            "{what} JSON field {field:?} must be an array"
        ))),
    }
}

fn json_string_list(
    obj: &Map<String, Value>,
    field: &str,
    what: &str,
) -> Result<Vec<String>, GeectlError> {
    let Some(items) = json_array_field(obj, field, what)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for item in items {
        match item {
            Value::String(value) if !value.trim().is_empty() => out.push(value.clone()),
            Value::String(_) => {
                return Err(json_meta_error(format!(
                    "{what} JSON field {field:?} must not be blank"
                )));
            }
            _ => {
                return Err(json_meta_error(format!(
                    "{what} JSON field {field:?} must be an array of strings"
                )));
            }
        }
    }
    Ok(out)
}

fn json_named_role(value: &Value, what: &str) -> Result<NamedRole, GeectlError> {
    let obj = json_object(value, what)?;
    json_check_keys(obj, &["name", "role", "email"], what)?;
    let name = json_required_string(obj, "name", what)?;
    let role = json_required_string(obj, "role", what)?;
    // The XML file path validates names and roles before any write;
    // the JSON path must not let an invalid name or an ungrantable
    // role reach the PUT.
    if !valid_obs_name(&name) {
        return Err(json_meta_error(format!(
            "invalid OBS {what} name: {name:?}"
        )));
    }
    validate_role(&role, &format!("{what} {name}"))?;
    // OBS meta carries no email on a role: the XML writer never
    // persists one, so a JSON file carrying one is not a faithful
    // typed-meta document.
    if json_optional_string(obj, "email", what)?.is_some() {
        return Err(json_meta_error(format!(
            "{what} JSON field \"email\" is not part of OBS meta and is never persisted; remove it"
        )));
    }
    Ok(NamedRole {
        name,
        role,
        email: None,
        realname: None,
    })
}

fn json_named_roles(
    obj: &Map<String, Value>,
    field: &str,
    what: &str,
) -> Result<Vec<NamedRole>, GeectlError> {
    let Some(items) = json_array_field(obj, field, what)? else {
        return Ok(Vec::new());
    };
    items
        .iter()
        .map(|item| json_named_role(item, what))
        .collect()
}

/// Two strings in one object: a repository path or host system
/// (`project` + `repository`), or a package devel pair (`project`
/// + `package`).
fn json_string_pair(
    value: &Value,
    first: &str,
    second: &str,
    what: &str,
) -> Result<(String, String), GeectlError> {
    let obj = json_object(value, what)?;
    json_check_keys(obj, &[first, second], what)?;
    Ok((
        json_required_string(obj, first, what)?,
        json_required_string(obj, second, what)?,
    ))
}

fn json_download_master(value: &Value) -> Result<DownloadMaster, GeectlError> {
    let what = "download master";
    let obj = json_object(value, what)?;
    json_check_keys(obj, &["url", "sslfingerprint"], what)?;
    Ok(DownloadMaster {
        url: json_required_string(obj, "url", what)?,
        sslfingerprint: json_optional_non_blank_string(obj, "sslfingerprint", what)?,
    })
}

fn json_download(value: &Value) -> Result<RepositoryDownload, GeectlError> {
    let what = "download";
    let obj = json_object(value, what)?;
    json_check_keys(
        obj,
        &["arch", "url", "repotype", "archfilter", "pubkey", "master"],
        what,
    )?;
    let master = match obj.get("master") {
        None | Some(Value::Null) => None,
        Some(value) => Some(json_download_master(value)?),
    };
    let arch = json_optional_string(obj, "arch", what)?;
    let repotype = json_optional_string(obj, "repotype", what)?;
    // The arch and repotype are optional in the JSON shape but
    // required by the live write: blank is a misspelling of absent
    // there too, so the parse refuses it rather than reporting
    // dry-run success for a file the live write refuses — the same
    // fail-fast guard as the build-flag scopes.
    for (field, value) in [("arch", &arch), ("repotype", &repotype)] {
        if matches!(value, Some(value) if value.trim().is_empty()) {
            return Err(json_meta_error(format!(
                "{what} JSON field {field:?} must not be blank"
            )));
        }
    }
    // A repotype outside the server's enumeration fails the live
    // write, so the parse refuses it too — otherwise a dry-run
    // reports success for a file the live write refuses, the same
    // fail-fast guard as the blank check above.
    if let Some(repotype) = &repotype {
        if !crate::obs::build::DOWNLOAD_REPOTYPES.contains(&repotype.as_str()) {
            return Err(json_meta_error(format!(
                "{what} JSON field \"repotype\" value {repotype:?} is not one of {}",
                crate::obs::build::DOWNLOAD_REPOTYPES.join(", ")
            )));
        }
    }
    Ok(RepositoryDownload {
        arch,
        url: json_required_string(obj, "url", what)?,
        repotype,
        archfilter: json_optional_non_blank_string(obj, "archfilter", what)?,
        pubkey: json_optional_non_blank_string(obj, "pubkey", what)?,
        master,
    })
}

fn json_release_target(value: &Value) -> Result<ReleaseTarget, GeectlError> {
    let what = "release target";
    let obj = json_object(value, what)?;
    json_check_keys(obj, &["project", "repository", "trigger"], what)?;
    Ok(ReleaseTarget {
        project: json_required_string(obj, "project", what)?,
        repository: json_required_string(obj, "repository", what)?,
        trigger: json_optional_non_blank_string(obj, "trigger", what)?,
    })
}

fn json_repository(value: &Value) -> Result<Repository, GeectlError> {
    let what = "repository";
    let obj = json_object(value, what)?;
    json_check_keys(
        obj,
        &[
            "name",
            "arch",
            "paths",
            "rebuild",
            "block",
            "linkedbuild",
            "downloads",
            "release_targets",
            "hostsystem",
        ],
        what,
    )?;
    let mut paths = Vec::new();
    if let Some(items) = json_array_field(obj, "paths", what)? {
        for item in items {
            paths.push(json_string_pair(
                item,
                "project",
                "repository",
                "repository path",
            )?);
        }
    }
    let mut downloads = Vec::new();
    if let Some(items) = json_array_field(obj, "downloads", what)? {
        for item in items {
            downloads.push(json_download(item)?);
        }
    }
    let mut release_targets = Vec::new();
    if let Some(items) = json_array_field(obj, "release_targets", what)? {
        for item in items {
            release_targets.push(json_release_target(item)?);
        }
    }
    let mut hostsystem = Vec::new();
    if let Some(items) = json_array_field(obj, "hostsystem", what)? {
        for item in items {
            hostsystem.push(json_string_pair(
                item,
                "project",
                "repository",
                "repository hostsystem",
            )?);
        }
    }
    let repository = Repository {
        name: json_required_string(obj, "name", what)?,
        arch: json_string_list(obj, "arch", what)?,
        paths,
        rebuild: json_optional_non_blank_string(obj, "rebuild", what)?,
        block: json_optional_non_blank_string(obj, "block", what)?,
        linkedbuild: json_optional_non_blank_string(obj, "linkedbuild", what)?,
        downloads,
        release_targets,
        hostsystem,
    };
    validate_json_repository(&repository, what)?;
    Ok(repository)
}

/// The parse-time guards for one parsed repository: the rebuild,
/// block, and linkedbuild flags carry the server's enumerations,
/// and the name and every architecture must be valid OBS names
/// with no architecture listed twice (case-insensitively) — the field checks the live
/// write enforces (`validate_repository_entry` and
/// `validate_repository_settings`), so a dry run fails fast on
/// these fields instead of reporting success for a file the live
/// write refuses over them. The sibling `json_download` arm
/// applies the same fail-fast shape to its own fields. The rest of
/// the live-write validation still runs at the live write, not at
/// the parse.
fn validate_json_repository(repository: &Repository, what: &str) -> Result<(), GeectlError> {
    if !crate::obs_name::valid_obs_name(&repository.name) {
        return Err(json_meta_error(format!(
            "{what} JSON field \"name\" value {:?} is not a valid OBS name",
            repository.name
        )));
    }
    let mut seen_arches: Vec<String> = Vec::new();
    for arch in &repository.arch {
        if !crate::obs_name::valid_obs_name(arch) {
            return Err(json_meta_error(format!(
                "{what} JSON field \"arch\" value {arch:?} is not a valid OBS name"
            )));
        }
        let lower = arch.to_lowercase();
        if seen_arches.contains(&lower) {
            return Err(json_meta_error(format!(
                "{what} JSON field \"arch\" value {arch:?} is a duplicate architecture in repository {:?}",
                repository.name
            )));
        }
        seen_arches.push(lower);
    }
    for (field, value, allowed) in [
        ("rebuild", &repository.rebuild, "transitive, direct, local"),
        ("block", &repository.block, "all, local, never"),
        (
            "linkedbuild",
            &repository.linkedbuild,
            "off, localdep, all, alldirect, alldirect_or_localdep",
        ),
    ] {
        if let Some(value) = value {
            if !allowed.split(", ").any(|allowed| allowed == value.as_str()) {
                return Err(json_meta_error(format!(
                    "{what} JSON field \"{field}\" value {value:?} is not one of {allowed}"
                )));
            }
        }
    }
    Ok(())
}

fn json_repositories(obj: &Map<String, Value>) -> Result<Vec<Repository>, GeectlError> {
    let Some(items) = json_array_field(obj, "repositories", "project meta")? else {
        return Ok(Vec::new());
    };
    items.iter().map(json_repository).collect()
}

/// Parse a project meta from the typed JSON `remote project-meta`
/// emits: the same field names and shapes, so a get round-trips
/// into a whole-file set.
fn project_meta_from_json(text: &str) -> Result<ProjectMeta, GeectlError> {
    let value: Value = serde_json::from_str(text)
        .map_err(|err| json_meta_error(format!("project meta JSON is not valid JSON: {err}")))?;
    let what = "project meta";
    let obj = json_object(&value, what)?;
    json_check_keys(
        obj,
        &[
            "name",
            "title",
            "description",
            "url",
            "scmsync",
            "devel",
            "persons",
            "groups",
            "repositories",
        ],
        what,
    )?;
    Ok(ProjectMeta {
        name: json_required_string(obj, "name", what)?,
        title: json_optional_string(obj, "title", what)?,
        description: json_optional_string(obj, "description", what)?,
        url: json_optional_non_blank_string(obj, "url", what)?,
        scmsync: json_optional_non_blank_string(obj, "scmsync", what)?,
        devel: json_optional_non_blank_string(obj, "devel", what)?,
        persons: json_named_roles(obj, "persons", "person")?,
        groups: json_named_roles(obj, "groups", "group")?,
        repositories: json_repositories(obj)?,
    })
}

fn json_build_flag(value: &Value) -> Result<BuildFlag, GeectlError> {
    let what = "build flag";
    let obj = json_object(value, what)?;
    json_check_keys(obj, &["enabled", "repository", "arch"], what)?;
    let enabled = match obj.get("enabled") {
        Some(Value::Bool(enabled)) => *enabled,
        _ => {
            return Err(json_meta_error(format!(
                "{what} JSON field \"enabled\" is required and must be a boolean"
            )));
        }
    };
    let repository = json_optional_string(obj, "repository", what)?;
    let arch = json_optional_string(obj, "arch", what)?;
    // A blank scope is no scope: absent means all repositories or
    // architectures, so a blank string is a misspelling of absent,
    // not a scope — refuse it rather than emitting an empty
    // attribute.
    for (field, value) in [("repository", &repository), ("arch", &arch)] {
        if matches!(value, Some(value) if value.trim().is_empty()) {
            return Err(json_meta_error(format!(
                "{what} JSON field {field:?} must not be blank"
            )));
        }
    }
    Ok(BuildFlag {
        enabled,
        repository,
        arch,
    })
}

fn json_build_flags(obj: &Map<String, Value>) -> Result<Vec<BuildFlag>, GeectlError> {
    let Some(items) = json_array_field(obj, "build", "package meta")? else {
        return Ok(Vec::new());
    };
    items.iter().map(json_build_flag).collect()
}

/// Parse a package meta from the typed JSON `remote package-meta`
/// emits: the same field names and shapes, so a get round-trips
/// into a whole-file set.
fn package_meta_from_json(text: &str) -> Result<PackageMeta, GeectlError> {
    let value: Value = serde_json::from_str(text)
        .map_err(|err| json_meta_error(format!("package meta JSON is not valid JSON: {err}")))?;
    let what = "package meta";
    let obj = json_object(&value, what)?;
    json_check_keys(
        obj,
        &[
            "name",
            "project",
            "title",
            "description",
            "url",
            "scmsync",
            "releasename",
            "devel",
            "persons",
            "groups",
            "build",
        ],
        what,
    )?;
    let devel = match obj.get("devel") {
        None | Some(Value::Null) => None,
        Some(value) => Some(json_string_pair(
            value,
            "project",
            "package",
            "package devel",
        )?),
    };
    Ok(PackageMeta {
        name: json_required_string(obj, "name", what)?,
        project: json_required_string(obj, "project", what)?,
        title: json_optional_string(obj, "title", what)?,
        description: json_optional_string(obj, "description", what)?,
        url: json_optional_non_blank_string(obj, "url", what)?,
        scmsync: json_optional_non_blank_string(obj, "scmsync", what)?,
        releasename: json_optional_string(obj, "releasename", what)?,
        devel,
        persons: json_named_roles(obj, "persons", "person")?,
        groups: json_named_roles(obj, "groups", "group")?,
        build: json_build_flags(obj)?,
    })
}

/// The flags of a `set-project-meta` call: one optional value per
/// writable field, plus the parsed person changes. An absent field
/// flag keeps the current value.
struct ProjectMetaFlags {
    title: Option<String>,
    description: Option<String>,
    url: Option<String>,
    scmsync: Option<String>,
    devel_project: Option<String>,
    /// Grants from `--add-person`, parsed.
    add_person: Vec<RoleGrant>,
    /// Logins from `--remove-person`.
    remove_person: Vec<String>,
}

impl ProjectMetaFlags {
    /// True when any field flag is set: only then is the meta
    /// itself written (person flags write through the role calls).
    fn has_fields(&self) -> bool {
        self.title.is_some()
            || self.description.is_some()
            || self.url.is_some()
            || self.scmsync.is_some()
            || self.devel_project.is_some()
    }

    /// True when any person flag is set.
    fn has_person_changes(&self) -> bool {
        !self.add_person.is_empty() || !self.remove_person.is_empty()
    }
}

/// The flags of a `set-package-meta` call: one optional value per
/// writable field, plus the parsed person changes. An absent field
/// flag keeps the current value.
struct PackageMetaFlags {
    title: Option<String>,
    description: Option<String>,
    url: Option<String>,
    scmsync: Option<String>,
    releasename: Option<String>,
    devel_project: Option<String>,
    devel_package: Option<String>,
    /// Grants from `--add-person`, parsed.
    add_person: Vec<RoleGrant>,
    /// Logins from `--remove-person`.
    remove_person: Vec<String>,
}

impl PackageMetaFlags {
    /// True when any field flag is set: only then is the meta
    /// itself written (person flags write through the role calls).
    fn has_fields(&self) -> bool {
        self.title.is_some()
            || self.description.is_some()
            || self.url.is_some()
            || self.scmsync.is_some()
            || self.releasename.is_some()
            || self.devel_project.is_some()
            || self.devel_package.is_some()
    }

    /// True when any person flag is set.
    fn has_person_changes(&self) -> bool {
        !self.add_person.is_empty() || !self.remove_person.is_empty()
    }
}

/// Merge the given project-meta flags onto the current meta: a flag
/// replaces its field, an absent flag keeps the current value.
fn merge_project_meta(current: &ProjectMeta, flags: &ProjectMetaFlags) -> ProjectMeta {
    let mut merged = current.clone();
    if let Some(title) = &flags.title {
        merged.title = Some(title.clone());
    }
    if let Some(description) = &flags.description {
        merged.description = Some(description.clone());
    }
    if let Some(url) = &flags.url {
        merged.url = Some(url.clone());
    }
    if let Some(scmsync) = &flags.scmsync {
        merged.scmsync = Some(scmsync.clone());
    }
    if let Some(devel) = &flags.devel_project {
        merged.devel = Some(devel.clone());
    }
    merged
}

/// Merge the given package-meta flags onto the current meta: a flag
/// replaces its field, an absent flag keeps the current value. A
/// `--devel-project` without `--devel-package` keeps the current
/// devel package, or the package's own name when it has none. A
/// `--devel-package` without `--devel-project` keeps the current
/// devel project, and errors when the package has none — in dry-run
/// the current meta is unread, so the pair is an error there too.
fn merge_package_meta(
    current: &PackageMeta,
    flags: &PackageMetaFlags,
) -> Result<PackageMeta, GeectlError> {
    let mut merged = current.clone();
    if let Some(title) = &flags.title {
        merged.title = Some(title.clone());
    }
    if let Some(description) = &flags.description {
        merged.description = Some(description.clone());
    }
    if let Some(url) = &flags.url {
        merged.url = Some(url.clone());
    }
    if let Some(scmsync) = &flags.scmsync {
        merged.scmsync = Some(scmsync.clone());
    }
    if let Some(releasename) = &flags.releasename {
        merged.releasename = Some(releasename.clone());
    }
    match (&flags.devel_project, &flags.devel_package) {
        (Some(project), package) => {
            let package = match package {
                Some(package) => package.clone(),
                None => match &current.devel {
                    Some((_, package)) => package.clone(),
                    None => merged.name.clone(),
                },
            };
            merged.devel = Some((project.clone(), package));
        }
        (None, Some(package)) => {
            if let Some((project, _)) = &current.devel {
                merged.devel = Some((project.clone(), package.clone()));
            } else {
                return Err(GeectlError::new(
                    ErrorKind::InvalidInput,
                    "--devel-package needs --devel-project or a devel project already set on the package",
                ));
            }
        }
        (None, None) => {}
    }
    Ok(merged)
}

/// The project-meta fields a `set-project-meta` call sets, as
/// `name: value` entries for the result line. An empty flag set is
/// an input error: a write with nothing to write is a no-op.
fn project_meta_fields(flags: &ProjectMetaFlags) -> Result<Vec<String>, GeectlError> {
    let mut fields = Vec::new();
    if let Some(title) = &flags.title {
        fields.push(format!("title: {title}"));
    }
    if let Some(description) = &flags.description {
        fields.push(format!("description: {description}"));
    }
    if let Some(url) = &flags.url {
        fields.push(format!("url: {url}"));
    }
    if let Some(scmsync) = &flags.scmsync {
        fields.push(format!("scmsync: {scmsync}"));
    }
    if let Some(devel) = &flags.devel_project {
        fields.push(format!("devel-project: {devel}"));
    }
    for grant in &flags.add_person {
        fields.push(format!(
            "add-person: {}:{}",
            grant.person.as_deref().unwrap_or_default(),
            grant.role
        ));
    }
    for login in &flags.remove_person {
        fields.push(format!("remove-person: {login}"));
    }
    if fields.is_empty() {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            "set-project-meta needs at least one of --from-file, --title, --description, --url, --scmsync, --devel-project, --add-person, --remove-person",
        ));
    }
    Ok(fields)
}

/// The package-meta fields a `set-package-meta` call sets, as
/// `name: value` entries for the result line. An empty flag set is
/// an input error: a write with nothing to write is a no-op.
fn package_meta_fields(flags: &PackageMetaFlags) -> Result<Vec<String>, GeectlError> {
    let mut fields = Vec::new();
    if let Some(title) = &flags.title {
        fields.push(format!("title: {title}"));
    }
    if let Some(description) = &flags.description {
        fields.push(format!("description: {description}"));
    }
    if let Some(url) = &flags.url {
        fields.push(format!("url: {url}"));
    }
    if let Some(scmsync) = &flags.scmsync {
        fields.push(format!("scmsync: {scmsync}"));
    }
    if let Some(releasename) = &flags.releasename {
        fields.push(format!("releasename: {releasename}"));
    }
    if let Some(devel) = &flags.devel_project {
        fields.push(format!("devel-project: {devel}"));
    }
    if let Some(devel) = &flags.devel_package {
        fields.push(format!("devel-package: {devel}"));
    }
    for grant in &flags.add_person {
        fields.push(format!(
            "add-person: {}:{}",
            grant.person.as_deref().unwrap_or_default(),
            grant.role
        ));
    }
    for login in &flags.remove_person {
        fields.push(format!("remove-person: {login}"));
    }
    if fields.is_empty() {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            "set-package-meta needs at least one of --from-file, --title, --description, --url, --scmsync, --releasename, --devel-project, --devel-package, --add-person, --remove-person",
        ));
    }
    Ok(fields)
}

/// Drop the null and empty-array keys from a meta payload: in dry-run
/// the meta is flags-only, so a null or empty value means "not set by
/// the flags", not "cleared" — the live meta keeps those fields.
/// The dry-run payload carries only the fields the flags set.
fn dry_run_meta_payload(mut payload: Value) -> Value {
    if let Value::Object(map) = &mut payload {
        map.retain(|_, value| {
            !value.is_null() && !value.as_array().is_some_and(|items| items.is_empty())
        });
    }
    payload
}

/// Fail a live `set-*-meta` closed when no OBS credentials are
/// configured: the authenticated reads and the writes need them.
fn require_set_meta_credentials(client: &ObsClient<'_>, what: &str) -> Result<(), GeectlError> {
    if client.has_auth() {
        return Ok(());
    }
    Err(GeectlError::new(
        ErrorKind::ConfigError,
        format!("cannot set {what} without OBS credentials (GEECTL_OBS_APIKEY[_FILE] or GEECTL_OBS_USERNAME + GEECTL_OBS_PASSWORD[_FILE])"),
    ))
}

/// The `set-project-meta` result: the payload carries the meta as
/// written; the text states the write, or the dry-run plan. In
/// dry-run the payload drops null and empty-array keys; the
/// flags-only shape holds because the dry-run merge starts from
/// the empty meta.
fn set_project_meta_result(
    meta: &ProjectMeta,
    fields: &[String],
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let result_line = if dry_run {
        format!(
            "dry-run: would set project meta of {} ({})",
            meta.name,
            fields.join("; ")
        )
    } else {
        format!("set project meta of {} ({})", meta.name, fields.join("; "))
    };
    let payload = if dry_run {
        dry_run_meta_payload(project_meta_json(meta))
    } else {
        project_meta_json(meta)
    };
    mutation_result(
        payload,
        format!("project: {}", meta.name),
        result_line,
        dry_run,
        plan,
    )
}

/// The `set-package-meta` result: the payload carries the meta as
/// written; the text states the write, or the dry-run plan. In
/// dry-run the payload drops null and empty-array keys; the
/// flags-only shape holds because the dry-run merge starts from
/// the empty meta.
fn set_package_meta_result(
    meta: &PackageMeta,
    fields: &[String],
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let result_line = if dry_run {
        format!(
            "dry-run: would set package meta of {}/{} ({})",
            meta.project,
            meta.name,
            fields.join("; ")
        )
    } else {
        format!(
            "set package meta of {}/{} ({})",
            meta.project,
            meta.name,
            fields.join("; ")
        )
    };
    let payload = if dry_run {
        dry_run_meta_payload(package_meta_json(meta))
    } else {
        package_meta_json(meta)
    };
    mutation_result(
        payload,
        format!("project: {} package: {}", meta.project, meta.name),
        result_line,
        dry_run,
        plan,
    )
}

/// The `update-package-meta-from-spec` result: the payload carries
/// the coordinates and the spec file, when named; the text states
/// the update, or the dry-run plan.
fn update_package_meta_from_spec_result(
    project: &str,
    package: &str,
    spec: &Option<String>,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let payload = json!({
        "project": project,
        "package": package,
        "spec": spec,
    });
    let source = match spec {
        Some(spec) => format!("spec {spec}"),
        None => "the spec file".to_string(),
    };
    let result_line = if dry_run {
        format!("dry-run: would update package meta of {project}/{package} from {source}")
    } else {
        format!("updated package meta of {project}/{package} from {source}")
    };
    mutation_result(
        payload,
        format!("project: {project} package: {package}"),
        result_line,
        dry_run,
        plan,
    )
}

/// The `delete-project` result: the payload carries the options
/// and the comment; the text carries the options and leaves the
/// comment to the payload (a message, not an identifier).
fn delete_project_result(
    project: &str,
    options: &DeleteProjectOptions,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let payload = json!({
        "project": project,
        "recursive": options.recursive,
        "force": options.force,
        "comment": options.comment,
    });
    let mut parts: Vec<&str> = Vec::new();
    if options.recursive {
        parts.push("recursive");
    }
    if options.force {
        parts.push("force");
    }
    let suffix = if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join(", "))
    };
    let result_line = if dry_run {
        format!("dry-run: would delete project {project}{suffix}")
    } else {
        format!("deleted project {project}{suffix}")
    };
    mutation_result(
        payload,
        format!("project: {project}"),
        result_line,
        dry_run,
        plan,
    )
}

/// The `undelete-package` result: the payload carries the
/// coordinates; the text carries them too, in the header and the
/// result line.
fn undelete_package_result(
    project: &str,
    package: &str,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let payload = json!({
        "project": project,
        "package": package,
    });
    let result_line = if dry_run {
        format!("dry-run: would restore deleted package {package} in project {project}")
    } else {
        format!("restored deleted package {package} in project {project}")
    };
    mutation_result(
        payload,
        format!("project: {project} package: {package}"),
        result_line,
        dry_run,
        plan,
    )
}

/// The `undelete-project` result: the payload carries the project;
/// the text carries it too, in the header and the result line.
fn undelete_project_result(
    project: &str,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let payload = json!({
        "project": project,
    });
    let result_line = if dry_run {
        format!("dry-run: would restore deleted project {project}")
    } else {
        format!("restored deleted project {project}")
    };
    mutation_result(
        payload,
        format!("project: {project}"),
        result_line,
        dry_run,
        plan,
    )
}

/// Parse `--repository-map SOURCE=TARGET` values into
/// `(source, target)` pairs: the two sides split on the first `=`.
/// A value with no `=`, or an empty side, is an input error naming
/// the expected form.
fn parse_repository_map(mappings: &[String]) -> Result<Vec<(String, String)>, GeectlError> {
    mappings
        .iter()
        .map(|mapping| match mapping.split_once('=') {
            Some((source, target)) if !source.is_empty() && !target.is_empty() => {
                Ok((source.to_string(), target.to_string()))
            }
            _ => Err(GeectlError::new(
                ErrorKind::InvalidInput,
                format!("invalid repository mapping {mapping:?}: expected SOURCE=TARGET"),
            )),
        })
        .collect()
}

/// The option suffix for an aggregate result line: the set options
/// (the dry-run plan carries the same suffix).
fn aggregate_options_suffix(options: &AggregateOptions) -> String {
    let mut flags: Vec<String> = Vec::new();
    if options.no_sources {
        flags.push("no sources".to_string());
    }
    if options.disable_publish {
        flags.push("publish disabled".to_string());
    }
    if !options.repository_map.is_empty() {
        flags.push(format!(
            "{} repository mapping{}",
            options.repository_map.len(),
            if options.repository_map.len() == 1 {
                ""
            } else {
                "s"
            }
        ));
    }
    if flags.is_empty() {
        String::new()
    } else {
        format!(" ({})", flags.join(", "))
    }
}

/// The `aggregate-package` result: the payload carries the source,
/// the target, and the options; the text carries them too, in the
/// header and the result line.
fn aggregate_package_result(
    source_project: &str,
    source_package: &str,
    target_project: &str,
    target_package: &str,
    options: &AggregateOptions,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let payload = json!({
        "source_project": source_project,
        "source_package": source_package,
        "target_project": target_project,
        "target_package": target_package,
        "repository_map": options
            .repository_map
            .iter()
            .map(|(source, target)| json!({
                "source": source,
                "target": target,
            }))
            .collect::<Vec<_>>(),
        "no_sources": options.no_sources,
        "disable_publish": options.disable_publish,
    });
    let suffix = aggregate_options_suffix(options);
    let result_line = if dry_run {
        format!(
            "dry-run: would aggregate package {source_project}/{source_package} into {target_project}/{target_package}{suffix}"
        )
    } else {
        format!(
            "aggregated package {source_project}/{source_package} into {target_project}/{target_package}{suffix}"
        )
    };
    mutation_result(
        payload,
        format!(
            "source: {source_project}/{source_package} target: {target_project}/{target_package}"
        ),
        result_line,
        dry_run,
        plan,
    )
}

/// The option suffix for a release result line: the set options
/// (the dry-run plan carries the same suffix).
fn release_options_suffix(options: &ReleaseOptions) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(repository) = &options.repository {
        parts.push(format!("repository {repository}"));
    }
    if let Some(architecture) = &options.architecture {
        parts.push(format!("architecture {architecture}"));
    }
    if let Some(target_project) = &options.target_project {
        match &options.target_repository {
            Some(target_repository) => {
                parts.push(format!("to {target_project}/{target_repository}"));
            }
            None => parts.push(format!("to {target_project}")),
        }
    }
    if let Some(set_release) = &options.set_release {
        parts.push(format!("release tag {set_release}"));
    }
    if options.no_delay {
        parts.push("no delay".to_string());
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join(", "))
    }
}

/// The `release-package` result: the payload carries the options;
/// the text carries them too, in the result line.
fn release_package_result(
    project: &str,
    package: &str,
    options: &ReleaseOptions,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let payload = json!({
        "project": project,
        "package": package,
        "repository": options.repository,
        "architecture": options.architecture,
        "target_project": options.target_project,
        "target_repository": options.target_repository,
        "set_release": options.set_release,
        "no_delay": options.no_delay,
    });
    let suffix = release_options_suffix(options);
    let result_line = if dry_run {
        format!("dry-run: would release package {package} in project {project}{suffix}")
    } else {
        format!("released package {package} in project {project}{suffix}")
    };
    mutation_result(
        payload,
        format!("project: {project} package: {package}"),
        result_line,
        dry_run,
        plan,
    )
}

/// The `release-project` result: the payload carries the options;
/// the text carries them too, in the result line.
fn release_project_result(
    project: &str,
    options: &ReleaseOptions,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let payload = json!({
        "project": project,
        "repository": options.repository,
        "architecture": options.architecture,
        "target_project": options.target_project,
        "target_repository": options.target_repository,
        "set_release": options.set_release,
        "no_delay": options.no_delay,
    });
    let suffix = release_options_suffix(options);
    let result_line = if dry_run {
        format!("dry-run: would release project {project}{suffix}")
    } else {
        format!("released project {project}{suffix}")
    };
    mutation_result(
        payload,
        format!("project: {project}"),
        result_line,
        dry_run,
        plan,
    )
}

/// The `lock` result: the payload carries the scope and the
/// message; the text carries the scope and leaves the message to
/// the payload (a message, not an identifier).
fn lock_result(
    project: &str,
    package: Option<&str>,
    message: Option<&str>,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let (header, scope) = match package {
        Some(package) => (
            format!("project: {project} package: {package}"),
            format!("package {package} in project {project}"),
        ),
        None => (format!("project: {project}"), format!("project {project}")),
    };
    let result_line = if dry_run {
        format!("dry-run: would lock {scope}")
    } else {
        format!("locked {scope}")
    };
    mutation_result(
        json!({
            "project": project,
            "package": package,
            "message": message,
        }),
        header,
        result_line,
        dry_run,
        plan,
    )
}

/// The `unlock` result: the payload carries the scope and
/// the message; the text carries the scope and leaves the message
/// to the payload (a message, not an identifier).
fn unlock_result(
    project: &str,
    package: Option<&str>,
    message: &str,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let (header, scope) = match package {
        Some(package) => (
            format!("project: {project} package: {package}"),
            format!("package {package} in project {project}"),
        ),
        None => (format!("project: {project}"), format!("project {project}")),
    };
    let result_line = if dry_run {
        format!("dry-run: would unlock {scope}")
    } else {
        format!("unlocked {scope}")
    };
    mutation_result(
        json!({
            "project": project,
            "package": package,
            "message": message,
        }),
        header,
        result_line,
        dry_run,
        plan,
    )
}

/// The `add-channels` result: the payload carries the scope and
/// the mode; the text carries them too, in the result line.
fn add_channels_result(
    project: &str,
    package: Option<&str>,
    options: &AddChannelsOptions,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let (header, scope) = match package {
        Some(package) => (
            format!("project: {project} package: {package}"),
            format!("package {package} in project {project}"),
        ),
        None => (format!("project: {project}"), format!("project {project}")),
    };
    let suffix = add_channels_options_suffix(options);
    let result_line = if dry_run {
        format!("dry-run: would add channels to {scope}{suffix}")
    } else {
        format!("added channels to {scope}{suffix}")
    };
    mutation_result(
        json!({
            "project": project,
            "package": package,
            "enable_all": options.enable_all,
            "skip_disabled": options.skip_disabled,
        }),
        header,
        result_line,
        dry_run,
        plan,
    )
}

/// The option suffix for an add-channels result line: the set mode.
fn add_channels_options_suffix(options: &AddChannelsOptions) -> String {
    if options.enable_all {
        " (enable all)".to_string()
    } else if options.skip_disabled {
        " (skip disabled)".to_string()
    } else {
        String::new()
    }
}

/// The `add-containers` result: the payload carries the scope
/// and the flag; the text carries them too, in the result line.
fn add_containers_result(
    project: &str,
    package: &str,
    options: &AddContainersOptions,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let header = format!("project: {project} package: {package}");
    let suffix = if options.extend_package_names {
        " (extend package names)"
    } else {
        ""
    };
    let result_line = if dry_run {
        format!("dry-run: would add containers to package {package} in project {project}{suffix}")
    } else {
        format!("added containers to package {package} in project {project}{suffix}")
    };
    mutation_result(
        json!({
            "project": project,
            "package": package,
            "extend_package_names": options.extend_package_names,
        }),
        header,
        result_line,
        dry_run,
        plan,
    )
}

fn list_packages_result(project: &str, packages: Vec<String>) -> (Value, String) {
    packages_result("project", "project", project, packages)
}

fn devel_packages_result(devel_project: &str, packages: Vec<String>) -> (Value, String) {
    packages_result("devel_project", "devel-project", devel_project, packages)
}

/// One body for both package-list renderings: the payload carries
/// the project under `key`, the text a `{label}:` header over the
/// name table.
fn packages_result(
    key: &str,
    label: &str,
    project: &str,
    packages: Vec<String>,
) -> (Value, String) {
    let mut payload = serde_json::Map::new();
    payload.insert(key.to_string(), json!(project));
    payload.insert("packages".to_string(), json!(packages));
    (
        Value::Object(payload),
        with_header(
            &format!("{label}: {project}"),
            render_package_names(&packages),
        ),
    )
}

fn render_package_names(packages: &[String]) -> String {
    if packages.is_empty() {
        return "no packages".to_string();
    }
    let rows: Vec<Vec<String>> = packages.iter().map(|name| vec![name.clone()]).collect();
    render_table(&["NAME"], &rows)
}

/// The top-level project names as a table. No coordinate header:
/// the query names no project, package, or term to echo, so the
/// table is the whole rendering.
fn render_project_names(projects: &[String]) -> String {
    if projects.is_empty() {
        return "no projects".to_string();
    }
    let rows: Vec<Vec<String>> = projects.iter().map(|name| vec![name.clone()]).collect();
    render_table(&["NAME"], &rows)
}

/// Combine a mutation payload and its text lines: `dry_run` joins
/// the payload and goes right after the header line (the branch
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

/// Parse `--path PROJECT/REPOSITORY` values into
/// `(project, repository)` pairs: the two sides split on the first
/// `/`. A value with no `/`, or an empty side, is an input error
/// naming the expected form.
fn parse_repo_paths(paths: &[String]) -> Result<Vec<(String, String)>, GeectlError> {
    paths
        .iter()
        .map(|path| match path.split_once('/') {
            Some((project, repository)) if !project.is_empty() && !repository.is_empty() => {
                Ok((project.to_string(), repository.to_string()))
            }
            _ => Err(GeectlError::new(
                ErrorKind::InvalidInput,
                format!("invalid repository path {path:?}: expected PROJECT/REPOSITORY"),
            )),
        })
        .collect()
}

/// Parse `--add-person LOGIN:ROLE` values into role grants: the
/// two sides split on the first `:`. A value with no `:`, or an
/// empty side, is an input error naming the expected form. The
/// login is validated here, up front: a login is an OBS name, so
/// a value whose login side is not one fails as a login error,
/// not as a confusing role error for the text after the colon.
/// The role itself is validated by the library call, which runs
/// before the dry-run guard, so an invalid role fails in dry-run
/// too. Identical grants dedupe: a repeated `--add-person`
/// applies once.
fn parse_person_roles(values: &[String]) -> Result<Vec<RoleGrant>, GeectlError> {
    let mut grants = Vec::new();
    for value in values {
        let grant = match value.split_once(':') {
            Some((login, role)) if !login.is_empty() && !role.is_empty() => {
                if !valid_obs_name(login) {
                    return Err(GeectlError::new(
                        ErrorKind::InvalidInput,
                        format!("invalid OBS person name: {login:?}"),
                    ));
                }
                RoleGrant::person(login, role)
            }
            _ => {
                return Err(GeectlError::new(
                    ErrorKind::InvalidInput,
                    format!("invalid person role {value:?}: expected LOGIN:ROLE"),
                ));
            }
        };
        if !grants.iter().any(|held: &RoleGrant| {
            held.person.as_deref() == grant.person.as_deref() && held.role == grant.role
        }) {
            grants.push(grant);
        }
    }
    Ok(grants)
}

/// Validate `--remove-person LOGIN` values: every login must be a
/// valid OBS name. A login is a single name: `:` separates project
/// segments, so it can never appear in one — `valid_obs_name`
/// allows it for project names, so it is rejected here. The
/// library validates the login too, but only on the live path —
/// dry-run never reaches it — so the CLI validates up front and
/// both modes reject a bad login.
fn validate_person_logins(values: &[String]) -> Result<(), GeectlError> {
    for login in values {
        if !valid_obs_name(login) || login.contains(':') {
            return Err(GeectlError::new(
                ErrorKind::InvalidInput,
                format!("invalid OBS person name: {login:?}"),
            ));
        }
    }
    Ok(())
}

/// Dedupe `--remove-person` logins, keeping the first occurrence:
/// a repeated login would otherwise plan twice and fail on the
/// second removal, after the first already applied.
fn dedupe_logins(values: Vec<String>) -> Vec<String> {
    let mut kept = Vec::new();
    for value in values {
        if !kept.contains(&value) {
            kept.push(value);
        }
    }
    kept
}

/// Validate the `--add-person` roles up front: the library
/// validates them too, but only when the grant runs — after the
/// field write — so an invalid role would apply the fields first.
fn validate_person_roles(grants: &[RoleGrant], what: &str) -> Result<(), GeectlError> {
    for grant in grants {
        validate_role(&grant.role, what)?;
    }
    Ok(())
}

/// The roles `login` holds in `persons`, in meta order,
/// deduplicated.
fn roles_of_person<'a>(persons: &'a [NamedRole], login: &str) -> Vec<&'a str> {
    let mut roles = Vec::new();
    for entry in persons {
        if entry.name == login && !roles.contains(&entry.role.as_str()) {
            roles.push(entry.role.as_str());
        }
    }
    roles
}

/// Apply the `--add-person` grants to a meta's persons in memory,
/// so a dry-run result payload carries the persons the flags set.
/// A grant already present adds nothing, like the library call.
fn apply_person_adds(persons: &mut Vec<NamedRole>, grants: &[RoleGrant]) {
    for grant in grants {
        let name = grant.person.as_deref().unwrap_or_default();
        if !persons
            .iter()
            .any(|entry| entry.name == name && entry.role == grant.role)
        {
            persons.push(NamedRole {
                name: name.to_string(),
                role: grant.role.clone(),
                email: None,
                realname: None,
            });
        }
    }
}

/// The removal plan for `--remove-person` on a project: each
/// login with the roles it holds, from the meta as read. Computed
/// before any write, so a removal that cannot happen fails before
/// the fields apply: a login holding no role is an error, never a
/// silent no-op, and removing the last maintainer is refused. A
/// repeated login plans once. The last-maintainer refusal is
/// end-state aware: co-requested maintainer grants to someone who
/// is not being removed count — a handover in one call keeps a
/// maintainer — but a grant to a person being removed does not,
/// because the removal runs before that grant could apply. The
/// library refuses it per call too; without the pre-check a
/// multi-role removal would apply partially.
fn plan_project_removals(
    project: &str,
    current: &ProjectMeta,
    logins: &[String],
    adds: &[RoleGrant],
) -> Result<Vec<(String, Vec<String>)>, GeectlError> {
    let mut plan: Vec<(String, Vec<String>)> = Vec::new();
    for login in logins {
        if plan.iter().any(|(held, _)| held == login) {
            continue;
        }
        let roles = roles_of_person(&current.persons, login);
        if roles.is_empty() {
            return Err(GeectlError::new(
                ErrorKind::InvalidInput,
                format!("person {login} holds no role on project {project}"),
            ));
        }
        plan.push((
            login.clone(),
            roles.into_iter().map(str::to_string).collect(),
        ));
    }
    let removes_a_maintainer = plan
        .iter()
        .any(|(_, roles)| roles.iter().any(|role| role.as_str() == "maintainer"));
    if removes_a_maintainer {
        let kept_maintainer = current.persons.iter().any(|entry| {
            entry.role == "maintainer" && !plan.iter().any(|(login, _)| login == &entry.name)
        }) || current
            .groups
            .iter()
            .any(|entry| entry.role == "maintainer")
            || adds.iter().any(|grant| {
                grant.role == "maintainer"
                    && grant
                        .person
                        .as_deref()
                        .is_some_and(|name| !plan.iter().any(|(login, _)| login.as_str() == name))
            });
        if !kept_maintainer {
            return Err(GeectlError::new(
                ErrorKind::InvalidInput,
                format!("refusing to remove the last maintainer of project {project}: the project would have no maintainer left; grant a maintainer role to someone who is not being removed first"),
            ));
        }
    }
    Ok(plan)
}

/// The removal plan for `--remove-person` on a package: same
/// terms as `plan_project_removals`, except removing the last
/// package maintainer is allowed — the project maintainers still
/// cover the package. A repeated login plans once.
fn plan_package_removals(
    project: &str,
    package: &str,
    current: &PackageMeta,
    logins: &[String],
) -> Result<Vec<(String, Vec<String>)>, GeectlError> {
    let mut plan = Vec::new();
    for login in logins {
        if plan.iter().any(|(held, _)| held == login) {
            continue;
        }
        let roles = roles_of_person(&current.persons, login);
        if roles.is_empty() {
            return Err(GeectlError::new(
                ErrorKind::InvalidInput,
                format!("person {login} holds no role on package {project}/{package}"),
            ));
        }
        plan.push((
            login.clone(),
            roles.into_iter().map(str::to_string).collect(),
        ));
    }
    Ok(plan)
}

/// Apply the person flags of a `set-project-meta` call: removals
/// first, then additions, so the pair moves a person to a new role.
/// A maintainer grant to someone who is not being removed applies
/// before the removals, so a handover in one call keeps a
/// maintainer (the plan already counted it). Removals run from
/// the pre-validated plan, one library removal per role
/// (force-confirmed: the flag names the person to remove). In
/// dry-run a removal records a whole-person plan entry — the roles
/// are unread there, and the entry says so — while an addition
/// records its own per-role entry through the library call.
fn apply_project_person_changes(
    client: &ObsClient<'_>,
    project: &str,
    removals: &[(String, Vec<String>)],
    flags: &ProjectMetaFlags,
    dry_run: &DryRun,
) -> Result<(), GeectlError> {
    // A maintainer grant to someone who is not being removed runs
    // before the removals: without it the removal of the last
    // maintainer would fail before the grant could restore one.
    let (pre_grants, post_grants): (Vec<&RoleGrant>, Vec<&RoleGrant>) =
        flags.add_person.iter().partition(|grant| {
            grant.role == "maintainer"
                && grant.person.as_deref().is_some_and(|name| {
                    !flags
                        .remove_person
                        .iter()
                        .any(|login| login.as_str() == name)
                })
        });
    for grant in pre_grants {
        client.role_add_project(project, grant, dry_run)?;
    }
    if dry_run.enabled() {
        for login in &flags.remove_person {
            dry_run.note(&format!(
                "would: remove person {login} from project {project} (unverified: dry-run does not read the live meta)"
            ));
        }
    } else {
        for (login, roles) in removals {
            for role in roles {
                client.role_remove_project(
                    project,
                    &RoleGrant::person(login, role),
                    true,
                    dry_run,
                )?;
            }
        }
    }
    for grant in post_grants {
        client.role_add_project(project, grant, dry_run)?;
    }
    Ok(())
}

/// Apply the person flags of a `set-package-meta` call: same terms
/// as `apply_project_person_changes`.
fn apply_package_person_changes(
    client: &ObsClient<'_>,
    project: &str,
    package: &str,
    removals: &[(String, Vec<String>)],
    flags: &PackageMetaFlags,
    dry_run: &DryRun,
    bypass: DevelGuardBypass,
) -> Result<(), GeectlError> {
    // The opt-in devel-project guard: off by default,
    // `--force` bypasses it. Person changes write the package
    // meta through the role calls, so they need the same guard
    // as the field write in `set_package_meta` — without it a
    // person-only change into a devel project would proceed
    // unguarded. It runs before the dry-run plan, so the plan
    // refuses a write the live path would refuse; it runs only
    // when there is a person change to apply.
    if flags.has_person_changes() {
        refuse_devel_project_target(client, project, package, "set-package-meta", bypass)?;
    }
    if dry_run.enabled() {
        for login in &flags.remove_person {
            dry_run.note(&format!(
                "would: remove person {login} from package {project}/{package} (unverified: dry-run does not read the live meta)"
            ));
        }
    } else {
        for (login, roles) in removals {
            for role in roles {
                client.role_remove_package(
                    project,
                    package,
                    &RoleGrant::person(login, role),
                    true,
                    dry_run,
                )?;
            }
        }
    }
    for grant in &flags.add_person {
        client.role_add_package(project, package, grant, dry_run)?;
    }
    Ok(())
}

fn maintainers_result(
    project: &str,
    package: &str,
    maintainers: Vec<NamedRole>,
) -> (Value, String) {
    let payload = json!({
        "project": project,
        "package": package,
        "maintainers": maintainers.iter().map(named_role_json).collect::<Vec<_>>(),
    });
    (
        payload,
        with_header(
            &format!("project: {project} package: {package}"),
            render_maintainers(&maintainers),
        ),
    )
}

fn render_maintainers(maintainers: &[NamedRole]) -> String {
    if maintainers.is_empty() {
        return "no maintainers".to_string();
    }
    // The name and email are stripped at the render, leaving a
    // marker where characters were removed.
    let rows: Vec<Vec<String>> = maintainers
        .iter()
        .map(|role| {
            vec![
                strip_terminal_controls_marked(&role.name),
                role.role.clone(),
                role.email
                    .as_deref()
                    .map(strip_terminal_controls_marked)
                    .unwrap_or_default(),
            ]
        })
        .collect();
    render_table(&["NAME", "ROLE", "EMAIL"], &rows)
}

/// The OBS scope of a maintainer row: whether the owner entry
/// carrying the name names the package itself or the project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ObsMaintainerScope {
    Package,
    Project,
}

impl ObsMaintainerScope {
    fn as_str(self) -> &'static str {
        match self {
            ObsMaintainerScope::Package => "package",
            ObsMaintainerScope::Project => "project",
        }
    }
}

/// One maintainer in the union of the OBS index and the git
/// `_maintainership.json` index: the login (a git group carries
/// its `@` prefix), the indexes naming it, the OBS scope when the
/// OBS index names it, and the OBS email when the OBS index
/// carries one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct UnionMaintainer {
    name: String,
    sources: Vec<&'static str>,
    obs_scope: Option<ObsMaintainerScope>,
    email: Option<String>,
}

/// The OBS maintainers of a package with their scope: the owners
/// filtered to role `maintainer` (persons and groups), as
/// `client.maintainers` reports them, but keeping whether each
/// owner entry names the package itself. A name the package
/// itself names is package scope; any other entry — the project
/// fallback — is project scope.
fn obs_maintainers_with_scope(
    owners: &[Owner],
    package: &str,
) -> Vec<(String, ObsMaintainerScope, Option<String>)> {
    let mut rows = Vec::new();
    for owner in owners {
        let scope = if owner.package.as_deref() == Some(package) {
            ObsMaintainerScope::Package
        } else {
            ObsMaintainerScope::Project
        };
        for role in owner.persons.iter().chain(owner.groups.iter()) {
            if role.role == "maintainer" {
                rows.push((role.name.clone(), scope, role.email.clone()));
            }
        }
    }
    rows
}

/// Merge the OBS maintainers and the git package maintainers
/// into one sorted, de-duplicated list: a name in both indexes
/// is one row naming both sources. The match is ASCII case-insensitive:
/// an OBS/Gitea login case divergence is one row, not two, and
/// the first-seen spelling wins. The OBS scope is `package`
/// when any OBS entry carrying the name names the package
/// itself, else `project`. The email is the OBS one — the git
/// index carries none — and the first non-None OBS email in row
/// order wins when a name carries two (package and project scope).
fn union_maintainers(
    obs: Vec<(String, ObsMaintainerScope, Option<String>)>,
    git: Vec<String>,
) -> Vec<UnionMaintainer> {
    let mut rows: Vec<UnionMaintainer> = Vec::new();
    for (name, scope, email) in obs {
        match rows
            .iter_mut()
            .find(|row| row.name.eq_ignore_ascii_case(&name))
        {
            Some(row) => {
                if row.obs_scope == Some(ObsMaintainerScope::Project)
                    && scope == ObsMaintainerScope::Package
                {
                    row.obs_scope = Some(ObsMaintainerScope::Package);
                }
                if row.email.is_none() {
                    row.email = email;
                }
            }
            None => rows.push(UnionMaintainer {
                name,
                sources: vec!["obs"],
                obs_scope: Some(scope),
                email,
            }),
        }
    }
    for name in git {
        match rows
            .iter_mut()
            .find(|row| row.name.eq_ignore_ascii_case(&name))
        {
            Some(row) => {
                if !row.sources.contains(&"git") {
                    row.sources.push("git");
                }
            }
            None => rows.push(UnionMaintainer {
                name,
                sources: vec!["git"],
                obs_scope: None,
                email: None,
            }),
        }
    }
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    rows
}

fn maintainers_union_result(
    project: &str,
    package: &str,
    git_repo: Option<&str>,
    git_status: &str,
    maintainers: Vec<UnionMaintainer>,
) -> (Value, String) {
    let payload = json!({
        "project": project,
        "package": package,
        "git_repo": git_repo,
        "git_status": git_status,
        "maintainers": maintainers.iter().map(union_maintainer_json).collect::<Vec<_>>(),
    });
    (
        payload,
        with_header(
            &format!("project: {project} package: {package}"),
            render_union_maintainers(git_repo, git_status, package, &maintainers),
        ),
    )
}

fn union_maintainer_json(maintainer: &UnionMaintainer) -> Value {
    json!({
        "name": maintainer.name,
        "sources": maintainer.sources,
        "obs_scope": maintainer.obs_scope.map(ObsMaintainerScope::as_str),
        "email": maintainer.email,
    })
}

/// The union as text: the git line first — which repo was
/// consulted and what it held — then the table, or `no
/// maintainers` when neither index names anyone.
fn render_union_maintainers(
    git_repo: Option<&str>,
    git_status: &str,
    package: &str,
    maintainers: &[UnionMaintainer],
) -> String {
    let git_line = match (git_repo, git_status) {
        (Some(repo), "ok") => format!("git: {repo}"),
        (Some(repo), "no-file") => format!("git: {repo} (no _maintainership.json)"),
        (Some(repo), "no-entry") => format!("git: {repo} (no entry for {package})"),
        (None, _) => "git: none".to_string(),
        (Some(repo), _) => format!("git: {repo}"),
    };
    if maintainers.is_empty() {
        return format!(
            "{git_line}
no maintainers"
        );
    }
    let rows: Vec<Vec<String>> = maintainers
        .iter()
        .map(|maintainer| {
            vec![
                strip_terminal_controls_marked(&maintainer.name),
                maintainer.sources.join(", "),
                maintainer
                    .obs_scope
                    .map(ObsMaintainerScope::as_str)
                    .unwrap_or("-")
                    .to_string(),
                maintainer
                    .email
                    .as_deref()
                    .map(strip_terminal_controls_marked)
                    .unwrap_or_else(|| "-".to_string()),
            ]
        })
        .collect();
    format!(
        "{git_line}
{}",
        render_table(&["NAME", "SOURCES", "OBS_SCOPE", "EMAIL"], &rows)
    )
}

fn link_target_result(
    project: &str,
    package: &str,
    target: &Option<(String, String)>,
) -> (Value, String) {
    let payload = json!({
        "project": project,
        "package": package,
        "target": target.as_ref().map(|(project, package)| json!({
            "project": project,
            "package": package,
        })),
    });
    let text = match target {
        Some((project, package)) => format!("link: {project}/{package}"),
        None => "no link".to_string(),
    };
    (
        payload,
        with_header(&format!("project: {project} package: {package}"), text),
    )
}

/// The `expand-link` result: the payload carries the package, the
/// link target and baserev when it is a link, and the merged files
/// (name + md5); the text carries the package header, the link
/// line, and the files as the `list-files` table.
fn expand_link_result(
    project: &str,
    package: &str,
    rev: Option<&RevisionSpec>,
    expanded: &ExpandedLink,
) -> (Value, String) {
    let payload = json!({
        "project": project,
        "package": package,
        "rev": match rev {
            None => Value::Null,
            Some(RevisionSpec::Rev(n)) => json!(n),
            Some(RevisionSpec::Md5(md5)) => json!(md5),
            Some(RevisionSpec::Sha(sha)) => json!(sha),
        },
        "target": expanded.target.as_ref().map(|(project, package)| json!({
            "project": project,
            "package": package,
        })),
        "baserev": expanded.baserev,
        "branch": expanded.branch,
        "files": expanded
            .files
            .iter()
            .map(source_file_json)
            .collect::<Vec<_>>(),
    });
    let link_line = match &expanded.target {
        Some((target_project, target_package)) => {
            let mut line = format!("link: {target_project}/{target_package}");
            if let Some(baserev) = &expanded.baserev {
                line.push_str(&format!(" baserev: {baserev}"));
            }
            if expanded.branch {
                line.push_str(" (branch)");
            }
            line
        }
        None => "no link".to_string(),
    };
    (
        payload,
        with_header(
            &format!("project: {project} package: {package}"),
            format!("{link_line}\n{}", render_source_files(&expanded.files)),
        ),
    )
}

fn devel_project_result(
    target: &str,
    package: &str,
    devel: Option<(String, String)>,
) -> (Value, String) {
    let payload = json!({
        "project": target,
        "package": package,
        "devel_project": devel.as_ref().map(|(project, _)| project),
        "devel_package": devel.as_ref().map(|(_, devel_package)| devel_package),
    });
    let text = match &devel {
        Some((project, devel_package)) => {
            format!("devel project: {project} package: {devel_package}")
        }
        None => "no devel project".to_string(),
    };
    (
        payload,
        with_header(&format!("project: {target} package: {package}"), text),
    )
}

/// The `versions` result: the payload carries the package and one
/// product/version pair per still-supported product (null when the
/// product does not carry the package); the text carries the package
/// header and the same pairs as a table, with `-` for no version.
fn versions_result(package: &str, versions: Vec<ProductVersion>) -> (Value, String) {
    // The version is server-parsed spec text: the payload keeps it
    // raw, like the other builders, and only the table strips it at
    // the render, leaving a marker where characters were removed.
    let payload = json!({
        "package": package,
        "versions": versions
            .iter()
            .map(|entry| json!({
                "product": entry.product,
                "version": entry.version,
            }))
            .collect::<Vec<_>>(),
    });
    let rows: Vec<Vec<String>> = versions
        .iter()
        .map(|entry| {
            vec![
                entry.product.clone(),
                entry
                    .version
                    .as_deref()
                    .map(strip_terminal_controls_marked)
                    .unwrap_or_else(|| "-".to_string()),
            ]
        })
        .collect();
    (
        payload,
        with_header(
            &format!("package: {package}"),
            render_table(&["product", "version"], &rows),
        ),
    )
}

/// Keep only exact-name matches when `exact` is set; otherwise the
/// matches as returned (substring matches on name, title, and
/// description). The library has no exact search, so the filter runs
/// here — this is what makes osc's default reachable from the CLI.
fn apply_exact<T>(
    matches: Vec<T>,
    term: &str,
    exact: bool,
    name_of: impl Fn(&T) -> &str,
) -> Vec<T> {
    if !exact {
        return matches;
    }
    matches
        .into_iter()
        .filter(|match_| name_of(match_) == term)
        .collect()
}

// ---------------------------------------------------------------------
// JSON payload builders: typed values only, no XML anywhere.
// ---------------------------------------------------------------------

fn named_role_json(role: &NamedRole) -> Value {
    json!({
        "name": role.name,
        "role": role.role,
        "email": role.email,
    })
}

fn repository_json(repository: &Repository) -> Value {
    // The full shape: a get must round-trip into a whole-file set
    // without dropping rebuild/block/linkedbuild, downloads,
    // release targets, or host systems — a lossy get would silently
    // drop them on the write.
    json!({
        "name": repository.name,
        "arch": repository.arch,
        "paths": repository
            .paths
            .iter()
            .map(|(project, repository)| json!({
                "project": project,
                "repository": repository,
            }))
            .collect::<Vec<_>>(),
        "rebuild": repository.rebuild,
        "block": repository.block,
        "linkedbuild": repository.linkedbuild,
        "downloads": repository
            .downloads
            .iter()
            .map(|download| json!({
                "arch": download.arch,
                "url": download.url,
                "repotype": download.repotype,
                "archfilter": download.archfilter,
                "pubkey": download.pubkey,
                "master": download.master.as_ref().map(|master| json!({
                    "url": master.url,
                    "sslfingerprint": master.sslfingerprint,
                })),
            }))
            .collect::<Vec<_>>(),
        "release_targets": repository
            .release_targets
            .iter()
            .map(|target| json!({
                "project": target.project,
                "repository": target.repository,
                "trigger": target.trigger,
            }))
            .collect::<Vec<_>>(),
        "hostsystem": repository
            .hostsystem
            .iter()
            .map(|(project, repository)| json!({
                "project": project,
                "repository": repository,
            }))
            .collect::<Vec<_>>(),
    })
}

fn source_file_json(file: &SourceFile) -> Value {
    json!({
        "name": file.name,
        "size": file.size,
        "mtime": file.mtime,
        "md5": file.md5,
    })
}

fn history_entry_json(entry: &HistoryEntry) -> Value {
    json!({
        "rev": entry.rev,
        "vrev": entry.vrev,
        "srcmd5": entry.srcmd5,
        "version": entry.version,
        "time": entry.time,
        "user": entry.user,
        "comment": entry.comment,
        "request_id": entry.request_id,
    })
}

fn file_patch_json(patch: &FilePatch) -> Value {
    json!({
        "filename": patch.filename,
        "status": file_patch_status(patch.status),
        "diff": patch.diff,
    })
}

fn package_diff_json(diff: &PackageDiff) -> Value {
    json!({
        "name": diff.name,
        "status": package_diff_status(diff.status),
        "files": diff.files.iter().map(file_patch_json).collect::<Vec<_>>(),
        "requests": diff.requests,
    })
}

/// A role in an owner payload: the shared role fields plus the
/// realname `whois()` filled in, so the payload carries what the
/// verbose text renders (`realname` is null for groups and for
/// persons whose `whois()` carries none).
fn owner_named_role_json(role: &NamedRole) -> Value {
    json!({
        "name": role.name,
        "role": role.role,
        "email": role.email,
        "realname": role.realname,
    })
}

fn owner_json(owner: &Owner) -> Value {
    json!({
        "root_project": owner.root_project,
        "project": owner.project,
        "package": owner.package,
        "persons": owner
            .persons
            .iter()
            .map(owner_named_role_json)
            .collect::<Vec<_>>(),
        "groups": owner
            .groups
            .iter()
            .map(owner_named_role_json)
            .collect::<Vec<_>>(),
    })
}

fn package_match_json(match_: &PackageMatch) -> Value {
    json!({
        "name": match_.name,
        "project": match_.project,
        "title": match_.title,
        "description": match_.description,
    })
}

fn project_match_json(match_: &ProjectMatch) -> Value {
    json!({
        "name": match_.name,
        "title": match_.title,
        "description": match_.description,
    })
}

fn staged_request_json(request: &StagedRequest) -> Value {
    json!({
        "id": request.id,
        "type": request.request_type,
        "creator": request.creator,
        "state": request.state,
        "package": request.package,
        "superseded_by": request.superseded_by,
    })
}

fn staging_project_json(project: &StagingProject) -> Value {
    json!({
        "name": project.name,
        "state": project.state,
        "staged_requests": project
            .staged_requests
            .as_ref()
            .map(|requests| requests.iter().map(staged_request_json).collect::<Vec<_>>()),
        "untracked_requests": project
            .untracked_requests
            .as_ref()
            .map(|requests| requests.iter().map(staged_request_json).collect::<Vec<_>>()),
        "obsolete_requests": project
            .obsolete_requests
            .as_ref()
            .map(|requests| requests.iter().map(staged_request_json).collect::<Vec<_>>()),
    })
}

fn project_meta_json(meta: &ProjectMeta) -> Value {
    json!({
        "name": meta.name,
        "title": meta.title,
        "description": meta.description,
        "url": meta.url,
        "scmsync": meta.scmsync,
        "devel": meta.devel,
        "persons": meta.persons.iter().map(named_role_json).collect::<Vec<_>>(),
        "groups": meta.groups.iter().map(named_role_json).collect::<Vec<_>>(),
        "repositories": meta
            .repositories
            .iter()
            .map(repository_json)
            .collect::<Vec<_>>(),
    })
}

fn package_meta_json(meta: &PackageMeta) -> Value {
    json!({
        "name": meta.name,
        "project": meta.project,
        "title": meta.title,
        "description": meta.description,
        "url": meta.url,
        "scmsync": meta.scmsync,
        "releasename": meta.releasename,
        "devel": meta.devel.as_ref().map(|(project, package)| json!({
            "project": project,
            "package": package,
        })),
        "persons": meta.persons.iter().map(named_role_json).collect::<Vec<_>>(),
        "groups": meta.groups.iter().map(named_role_json).collect::<Vec<_>>(),
        "build": meta
            .build
            .iter()
            .map(|flag| {
                json!({
                    "enabled": flag.enabled,
                    "repository": flag.repository,
                    "arch": flag.arch,
                })
            })
            .collect::<Vec<_>>(),
    })
}

/// The login a `whois` read looks up: the given login, or the
/// authenticated user's login when none is given. Fails closed
/// when the configured credentials carry no username.
fn resolve_whois_login(
    login: &Option<String>,
    credentials: &Credentials,
) -> Result<String, GeectlError> {
    match login {
        Some(login) => Ok(login.clone()),
        None => credentials.username().map(str::to_string).ok_or_else(|| {
            GeectlError::new(
                ErrorKind::ConfigError,
                "remote whois with no login needs OBS Basic credentials (unset the OBS API key first, then set GEECTL_OBS_USERNAME + GEECTL_OBS_PASSWORD or GEECTL_OBS_PASSWORD_FILE)",
            )
        }),
    }
}

fn person_json(person: &Person) -> Value {
    json!({
        "login": person.login,
        "email": person.email,
        "realname": person.realname,
        "state": person.state,
    })
}

/// The `group-members` result as JSON: the group and the member
/// logins, in server order. The text opens with the coordinate
/// header, then one login per line; a group with no members reads
/// `no members`. Logins are server strings: strip terminal
/// controls (visibly marked) and flatten newlines, so a login
/// cannot inject a line or an escape sequence.
fn group_members_result(group: &str, members: &[String]) -> (Value, String) {
    let payload = json!({
        "group": group,
        "members": members,
    });
    let text = if members.is_empty() {
        format!("group: {group}\nno members")
    } else {
        let one_line = |value: &str| strip_terminal_controls_marked(value).replace('\n', " ");
        format!(
            "group: {group}\n{}",
            members
                .iter()
                .map(|member| one_line(member))
                .collect::<Vec<_>>()
                .join("\n")
        )
    };
    (payload, text)
}

fn file_patch_status(status: FilePatchStatus) -> &'static str {
    match status {
        FilePatchStatus::Added => "added",
        FilePatchStatus::Modified => "modified",
        FilePatchStatus::Deleted => "deleted",
    }
}

fn package_diff_status(status: PackageDiffStatus) -> &'static str {
    match status {
        PackageDiffStatus::Identical => "identical",
        PackageDiffStatus::Differs => "differs",
        PackageDiffStatus::OnlyInOld => "only-in-old",
        PackageDiffStatus::OnlyInNew => "only-in-new",
    }
}

// ---------------------------------------------------------------------
// Text renderers. Tables have a header row and space-aligned columns,
// no borders, no truncation. Long free text (descriptions, comments)
// and verification values (md5, srcmd5) live in the JSON payload only.
// ---------------------------------------------------------------------

/// Render rows as a space-aligned table with a header row. Widths are
/// the widest value in the printed set, in characters.
fn render_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    // Server text reaches the terminal through these tables, and
    // `xml_unescape` decodes numeric references such as `&#27;`
    // into real control characters: strip them from every cell
    // before measuring or printing, so a crafted name cannot move
    // the cursor or inject terminal sequences. JSON output is
    // unaffected — it escapes structurally.
    let rows: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| cell.chars().filter(|c| !c.is_control()).collect())
                .collect()
        })
        .collect();
    let rows: &[Vec<String>] = &rows;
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

fn render_source_files(files: &[SourceFile]) -> String {
    if files.is_empty() {
        return "no files".to_string();
    }
    // md5 stays JSON-only: it is a verification value, not a
    // human-readable identifier.
    let rows: Vec<Vec<String>> = files
        .iter()
        .map(|file| {
            vec![
                file.name.clone(),
                file.size
                    .map(|size| size.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                file.mtime
                    .map(|mtime| mtime.to_string())
                    .unwrap_or_else(|| "-".to_string()),
            ]
        })
        .collect();
    render_table(&["NAME", "SIZE", "MTIME"], &rows)
}

fn render_history(entries: &[HistoryEntry]) -> String {
    if entries.is_empty() {
        return "no revisions".to_string();
    }
    // The comment is long free text and the srcmd5 a verification
    // value: both stay JSON-only.
    let rows: Vec<Vec<String>> = entries
        .iter()
        .map(|entry| {
            vec![
                entry.rev.to_string(),
                entry.vrev.to_string(),
                entry.version.clone().unwrap_or_else(|| "-".to_string()),
                entry
                    .time
                    .map(|time| time.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                entry.user.clone().unwrap_or_else(|| "-".to_string()),
                entry.request_id.clone().unwrap_or_else(|| "-".to_string()),
            ]
        })
        .collect();
    render_table(
        &["REV", "VREV", "VERSION", "TIME", "USER", "REQUEST"],
        &rows,
    )
}

fn render_revision_patch(patch: &RevisionPatch) -> String {
    if patch.files.is_empty() {
        if patch.rev == 1 {
            // Revision 1 created the package: there is no previous
            // revision to diff against, not "no changes".
            return "revision 1 has no previous revision to diff against".to_string();
        }
        return format!("no changes in revision {}", patch.rev);
    }
    render_file_patch_sections(&patch.files)
}

/// The per-file diff sections of a two-package diff, verbatim: one
/// `file: <name> (<status>)` header per file, then the unified diff
/// itself. A content rendering — the diffs are the server text, not
/// re-rendered.
fn render_diff_packages(files: &[FilePatch]) -> String {
    if files.is_empty() {
        return "no changes".to_string();
    }
    render_file_patch_sections(files)
}

/// One `file: <name> (<status>)` section per file patch, the diff
/// text verbatim underneath.
fn render_file_patch_sections(files: &[FilePatch]) -> String {
    let mut sections = Vec::new();
    for file in files {
        sections.push(format!(
            "file: {} ({})\n{}",
            file.filename,
            file_patch_status(file.status),
            file.diff
        ));
    }
    sections.join("\n")
}

fn render_named_roles(label: &str, roles: &[NamedRole]) -> Vec<String> {
    // The name is stripped at the render, leaving a marker where
    // characters were removed — meta roles round-trip to the server,
    // so the parse keeps the name verbatim.
    roles
        .iter()
        .map(|role| {
            format!(
                "{label} {} ({})",
                strip_terminal_controls_marked(&role.name),
                role.role
            )
        })
        .collect()
}

fn render_project_meta(meta: &ProjectMeta) -> String {
    let mut lines = vec![format!("name: {}", meta.name)];
    if let Some(title) = &meta.title {
        lines.push(format!("title: {}", strip_terminal_controls_marked(title)));
    }
    if let Some(description) = &meta.description {
        lines.push(format!(
            "description: {}",
            strip_terminal_controls_marked(description)
        ));
    }
    if let Some(url) = &meta.url {
        lines.push(format!("url: {url}"));
    }
    if let Some(scmsync) = &meta.scmsync {
        lines.push(format!("scmsync: {scmsync}"));
    }
    if let Some(devel) = &meta.devel {
        lines.push(format!("devel: {devel}"));
    }
    lines.extend(render_named_roles("person", &meta.persons));
    lines.extend(render_named_roles("group", &meta.groups));
    for repository in &meta.repositories {
        let arch = if repository.arch.is_empty() {
            "-".to_string()
        } else {
            repository.arch.join(", ")
        };
        let paths = if repository.paths.is_empty() {
            "-".to_string()
        } else {
            repository
                .paths
                .iter()
                .map(|(project, repository)| format!("{project}/{repository}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        lines.push(format!(
            "repository {}: arch {}; paths {}",
            repository.name, arch, paths
        ));
    }
    lines.join("\n")
}

fn render_package_meta(meta: &PackageMeta) -> String {
    let mut lines = vec![
        format!("name: {}", meta.name),
        format!("project: {}", meta.project),
    ];
    if let Some(title) = &meta.title {
        lines.push(format!("title: {}", strip_terminal_controls_marked(title)));
    }
    if let Some(description) = &meta.description {
        lines.push(format!(
            "description: {}",
            strip_terminal_controls_marked(description)
        ));
    }
    if let Some(url) = &meta.url {
        lines.push(format!("url: {url}"));
    }
    if let Some(scmsync) = &meta.scmsync {
        lines.push(format!("scmsync: {scmsync}"));
    }
    if let Some(releasename) = &meta.releasename {
        lines.push(format!("releasename: {releasename}"));
    }
    if let Some((project, package)) = &meta.devel {
        lines.push(format!("devel: {project}/{package}"));
    }
    lines.extend(render_named_roles("person", &meta.persons));
    lines.extend(render_named_roles("group", &meta.groups));
    for flag in &meta.build {
        let mut line = format!("build: {}", if flag.enabled { "enable" } else { "disable" });
        if let Some(repository) = &flag.repository {
            line.push_str(&format!(" repository={repository}"));
        }
        if let Some(arch) = &flag.arch {
            line.push_str(&format!(" arch={arch}"));
        }
        lines.push(line);
    }
    lines.join("\n")
}

/// Confirm the package reports git-backed and tracks `branch`,
/// by re-reading the package meta and the package's
/// `_scmsync.obsinfo` — the server's records, not the URL just
/// written. The meta is read first: its `<scmsync>` is the wired
/// repo, while the obsinfo URL is the last synced repo — the
/// backend rewrites obsinfo on every sync, so a concurrent
/// convert's sync lets the loser pass the obsinfo check against
/// its own snapshot. Two converts of one package pass the
/// pre-wire re-check together, and the second wire overwrites
/// the first, so the convert whose repo is not the wired one
/// fails here — once the winner's wire has landed — instead of
/// reporting success for a repo the package does not sync from.
/// A loser whose confirm meta read completes before the winner's
/// wire lands still succeeds, so exactly one wins in practice,
/// not by construction: the window is the sync lag against the
/// push time, since the backend must sync the loser before the
/// winner finishes its push and wire. The obsinfo read takes
/// `None` for the meta scmsync on purpose: passing the written
/// URL would short-circuit the read and return it unverified,
/// so the branch check would never run. The synced commit need
/// not be the pushed head itself: a newer commit can land
/// between the poll breaking and this re-read, so the commit
/// check applies the poll's `is_current` — the pushed head or a
/// descendant of it. The URL and the commit come from one
/// obsinfo snapshot: the commit is parsed from the same body the
/// URL check read, never a second GET — a winner's wire landing
/// between two reads would pass the URL check against the
/// loser's repo and the commit check against the loser's
/// still-synced commit. A wire landing after the single snapshot
/// is unavoidable check-then-report, but the two-read gap closes
/// in practice, not by construction. The commit is gated to
/// a full SHA first: a non-SHA server value is malformed data,
/// never an acceptance.
#[allow(clippy::too_many_arguments)]
fn confirm_convert_sync(
    client: &ObsClient,
    project: &str,
    package: &str,
    branch: &str,
    synced: &str,
    pushed_head: &str,
    expected_scmsync: &str,
    is_current: &dyn Fn(&str) -> bool,
) -> Result<(), GeectlError> {
    // The meta is the durable wire record: the backend rewrites
    // `_scmsync.obsinfo` on every sync, so the obsinfo check
    // below names the last synced repo, not the wired one. A meta
    // `<scmsync>` naming another repo is the proof a concurrent
    // convert overwrote this convert's wire. A meta without a
    // scmsync falls through to the obsinfo checks, which fail
    // closed when no sync record names this convert's repo.
    if let Some(url) = client
        .package_meta_authenticated(project, package)?
        .scmsync
        .filter(|url| !url.trim().is_empty())
    {
        if url != expected_scmsync {
            return Err(GeectlError::new(
                ErrorKind::InvalidInput,
                format!(
                    "package {project}/{package} became git-backed while converting (scmsync: {url}); nothing to convert"
                ),
            ));
        }
    }
    let body = match client.package_scmsync_with_obsinfo(None, project, package)? {
        Some((url, body)) => {
            if url != expected_scmsync {
                return Err(GeectlError::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "package {project}/{package} became git-backed while converting (scmsync: {url}); nothing to convert"
                    ),
                ));
            }
            body
        }
        None => {
            return Err(GeectlError::new(
                ErrorKind::ServerError,
                format!(
                    "the sync landed (synced commit {synced}), but {project}/{package} no longer reports a scmsync URL"
                ),
            ));
        }
    };
    // The tracked branch: the `trackingbranch:` line when the
    // scmsync pins a revision (the SLFO shape), else the
    // `revision:` line when it names a branch rather than a commit
    // (the plain `url#branch` shape — the backend writes no
    // `trackingbranch:` line there, so demanding one refuses every
    // branch-tracking sync). When neither names a branch, the
    // branch cannot be confirmed from obsinfo, and the commit
    // check below is the proof the sync landed on the pushed head.
    let tracked = body
        .as_deref()
        .and_then(parse_obsinfo_tracking_branch)
        .or_else(|| {
            body.as_deref()
                .and_then(parse_obsinfo_revision)
                .filter(|revision| !looks_like_full_commit_sha(revision))
        });
    match tracked {
        Some(tracking) if tracking == branch => {}
        Some(tracking) => {
            return Err(GeectlError::new(
                ErrorKind::ServerError,
                format!(
                    "{project}/{package} synced head {synced} but tracks branch {tracking} instead of {branch}"
                ),
            ));
        }
        None => {}
    }
    // The poll broke on a current commit, but the confirm checks
    // the synced commit from the same obsinfo snapshot the URL
    // check read, so the confirmation is against live state, not
    // the poll's last read — and one read cannot straddle a wire
    // change. A newer commit can land between the poll breaking
    // and this read, so the check applies the poll's
    // `is_current` — the pushed head or a descendant of it —
    // rather than demanding the exact pushed head. The commit is
    // a full SHA first: a non-SHA server value is malformed data
    // and fails closed, never an acceptance.
    match body.as_deref().and_then(parse_obsinfo_commit) {
        Some(commit) if looks_like_full_commit_sha(&commit) && is_current(&commit) => {}
        Some(commit) if !looks_like_full_commit_sha(&commit) => {
            return Err(GeectlError::new(
                ErrorKind::ServerError,
                format!(
                    "{project}/{package} reports a malformed synced commit {commit:?}: expected a full commit SHA"
                ),
            ));
        }
        Some(commit) => {
            return Err(GeectlError::new(
                ErrorKind::ServerError,
                format!(
                    "{project}/{package} synced commit {commit}, which is neither the pushed head {pushed_head} nor a descendant of it"
                ),
            ));
        }
        None => {
            return Err(GeectlError::new(
                ErrorKind::ServerError,
                format!(
                    "the sync landed (synced commit {synced}), but {project}/{package} reports no synced commit"
                ),
            ));
        }
    }
    Ok(())
}

/// How long the initial sync may take to land after the
/// scmsync wire: the scmsync harness waits 180s for a first sync,
/// and the first fetch of a new repo is slower than the re-syncs
/// the working-copy push polls for (60s), so the leaf waits on
/// the harness's value.
const CONVERT_SYNC_TIMEOUT: Duration = Duration::from_secs(180);
/// How often the sync poll re-reads `_scmsync.obsinfo`: the
/// harness's 10s.
const CONVERT_SYNC_POLL: Duration = Duration::from_secs(10);

/// Push the converted source and wire the package to it: build
/// the git repo in `root`, push it to the created repository,
/// write the scmsync, and wait for the OBS sync to land. The
/// caller wraps a failure with the created repo's name, so the
/// operator knows what to delete.
/// Build the scmsync URL a conversion wires: the clone URL plus
/// `#branch` by default, or the backend-fetchable base plus
/// `owner/repo#branch` when `--scmsync-base` names one. The
/// push still goes to the clone URL; only the wire differs, so a
/// backend that reaches Gitea by another name than the clone URL
/// carries (a test instance: the backend container fetches the
/// Gitea container by name, while the clone URL names loopback)
/// syncs the pushed head. Pure, so it is unit-testable.
fn convert_scmsync_url(
    clone_url: &str,
    scmsync_base: Option<&str>,
    branch: &str,
) -> Result<String, GeectlError> {
    match scmsync_base {
        Some(base) => {
            let base = validate_scmsync_base(base)?;
            let parsed = parse_scmsync_url(clone_url)?;
            let url = format!("{base}/{}/{}#{branch}", parsed.owner, parsed.repo);
            parse_scmsync_url(&url)?;
            Ok(url)
        }
        None => {
            let url = format!("{clone_url}#{branch}");
            parse_scmsync_url(&url)?;
            Ok(url)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn convert_to_gitea_push_and_wire(
    client: &ObsClient,
    gitea: &GiteaClient<'_>,
    project: &str,
    package: &str,
    branch: &str,
    clone_url: &str,
    scmsync_base: Option<&str>,
    token: &str,
    root: &Path,
    force: bool,
    dry_run: &DryRun,
) -> Result<(String, String, f64), GeectlError> {
    // The clone URL is server data: pin it to this client's
    // Gitea host and reject `?`/`#` — a `#` would truncate the
    // scmsync URL built from it, and a `?` query could carry a
    // trackingbranch that overrides the branch. The token header
    // is scoped to this host already; this pins the push and the
    // wire to it too. The parse also refuses a non-http(s)
    // scheme, so no `ext::` transport reaches git.
    if clone_url.contains('?') || clone_url.contains('#') {
        return Err(GeectlError::new(
            ErrorKind::ServerError,
            format!("unexpected Gitea clone URL for the created repository: {clone_url:?}"),
        ));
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
        return Err(GeectlError::new(
            ErrorKind::ConfigError,
            format!(
                "the Gitea clone URL {clone_url:?} is on another host; this client is configured for {}",
                gitea.base_url()
            ),
        ));
    }
    let scmsync_url = convert_scmsync_url(clone_url, scmsync_base, branch)?;
    // Build the git repo and push the source. The commit uses the
    // configured identity, or the synthesized pair written into
    // the repo-local config when no identity is configured
    // anywhere. The token goes into the push's environment as a
    // scoped header, never into argv.
    let git =
        |subcommand: &str, args: &[&str], env: &[(&str, &str)]| -> Result<String, GeectlError> {
            let output = run_git(root, subcommand, args, env)?;
            if output.success {
                Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
            } else {
                Err(git_error(subcommand, &output.stderr))
            }
        };
    // `--initial-branch=` carries the branch as a value, never
    // as a bare argument: a branch starting with `-` cannot parse
    // as an init option. The validator rejects one anyway; this
    // is the second half of the defense.
    let branch_arg = format!("--initial-branch={branch}");
    git("init", &[&branch_arg], &[])?;
    // `-f`: a shipped `.gitignore` matching the package's own
    // source would otherwise silently drop files from the push.
    git("add", &["-A", "-f"], &[])?;
    ensure_commit_identity(root)?;
    git(
        "commit",
        &["-m", &format!("Convert {project}/{package} to git-backed")],
        &[],
    )?;
    let head = git("rev-parse", &["HEAD"], &[])?;
    git("remote", &["add", "origin", clone_url], &[])?;
    let auth = GiteaAuth {
        token: Some(token),
        url: gitea.base_url(),
        ssh_key: None,
    };
    let mut header = String::new();
    let mut key = String::new();
    let mut env = token_env(&auth, &mut header, &mut key);
    env.push(("GIT_ALLOW_PROTOCOL", "http:https"));
    // The `--` keeps the branch a refspec, never an option: a
    // branch starting with `-` cannot parse as a push option
    // (and the validator rejects one anyway).
    git("push", &["--no-verify", "origin", "--", branch], &env)?;
    // Wire the package to sync from the new repo: the same
    // scmsync write `set-package-meta --scmsync` performs, so
    // the merge (keeping title, description, persons) and the
    // devel-project write guard behave identically.
    let flags = PackageMetaFlags {
        title: None,
        description: None,
        url: None,
        scmsync: Some(scmsync_url.clone()),
        releasename: None,
        devel_project: None,
        devel_package: None,
        add_person: Vec::new(),
        remove_person: Vec::new(),
    };
    // The meta is re-read immediately before the merge: the read
    // at the top of the conversion is tens of seconds old by now,
    // and a concurrent edit merged over it would silently revert,
    // while a concurrent scmsync wire would bypass the git-backed
    // re-check. A package that became git-backed in the meantime
    // is refused here, not wired over.
    let fresh = client.package_meta_authenticated(project, package)?;
    if let Some((url, _)) =
        client.package_scmsync_with_obsinfo(fresh.scmsync.clone(), project, package)?
    {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            format!(
                "package {project}/{package} became git-backed while converting (scmsync: {url}); nothing to convert"
            ),
        ));
    }
    let merged = merge_package_meta(&fresh, &flags)?;
    let bypass = DevelGuardBypass::from_flag(force);
    client.set_package_meta(project, package, &merged, dry_run, bypass)?;
    // The synced commit is the pushed head, or a descendant of
    // it: a newer commit pushed to the same branch while the poll
    // waits is what the backend fetches on its first sync. The
    // check fetches the branch tip, then asks git whether the
    // pushed head is the synced commit's ancestor; any failure
    // (fetch, merge-base) is "not yet", never false success.
    // The poll gates the value to a full SHA before calling this
    // check, so no server-provided symbolic or option-shaped
    // value reaches `merge-base` here.
    let is_current = |synced: &str| -> bool {
        if synced == head.as_str() {
            return true;
        }
        git("fetch", &["origin", branch], &env).is_ok()
            && git("merge-base", &["--is-ancestor", head.as_str(), synced], &[]).is_ok()
    };
    let (lag_secs, synced) = convert_poll_sync(
        client,
        project,
        package,
        &head,
        &scmsync_url,
        &is_current,
        CONVERT_SYNC_TIMEOUT,
        CONVERT_SYNC_POLL,
    )?;
    confirm_convert_sync(
        client,
        project,
        package,
        branch,
        &synced,
        &head,
        &scmsync_url,
        &is_current,
    )?;
    Ok((synced, scmsync_url, lag_secs))
}

/// Wait for the OBS side to sync the pushed head, polling every
/// `poll` until `timeout`. A sync read that fails (the obsinfo
/// file does not exist until the first sync lands) is "not yet",
/// not a failure: only the timeout fails, naming the last read
/// error when there is one — or the last synced commit, when the
/// OBS side synced a commit that is not the pushed head. A poll
/// that keeps seeing a non-current commit re-reads the scmsync
/// URL: when it names another repository, a concurrent convert
/// overwrote this convert's wire, and the poll fails fast as
/// became-git-backed instead of burning the full timeout. The
/// timeout and interval are parameters so the timeout error is
/// unit-testable with short values; the production call passes
/// the real constants.
///
/// The synced commit need not be the pushed head itself: a newer
/// commit pushed to the same branch while the poll waits is what
/// the backend fetches on its first sync, so the poll accepts any
/// synced commit `is_current` names — the pushed head or a
/// descendant of it — and returns the synced commit, so the
/// confirmation and the result report what OBS actually has, not
/// the head the convert pushed. A synced commit that is neither
/// (an unrelated or older head) keeps polling until the timeout.
/// A fetch or ancestry failure inside `is_current` is "not yet",
/// never false success: the poll only breaks on a commit the
/// check proved current. The synced commit is a full SHA first:
/// a server value that is not one — a branch name, an
/// abbreviation, an option-shaped string — is "not yet", never
/// an acceptance, so no server value flows verbatim into the
/// ancestry check.
#[allow(clippy::too_many_arguments)]
fn convert_poll_sync(
    client: &ObsClient,
    project: &str,
    package: &str,
    head: &str,
    expected_scmsync: &str,
    is_current: &dyn Fn(&str) -> bool,
    timeout: Duration,
    poll: Duration,
) -> Result<(f64, String), GeectlError> {
    let started = Instant::now();
    let deadline = started + timeout;
    let mut last_err: Option<String>;
    let mut last_seen: Option<String> = None;
    let synced = loop {
        let read = client.scmsync_commit(project, package);
        match &read {
            Ok(Some(commit)) if looks_like_full_commit_sha(commit) && is_current(commit) => {
                break commit.clone();
            }
            Ok(Some(commit)) if looks_like_full_commit_sha(commit) => {
                last_err = None;
                last_seen = Some(commit.clone());
            }
            Ok(_) => last_err = None,
            Err(err) => last_err = Some(err.to_string()),
        }
        // Fail fast when the package is wired to another repo: a
        // concurrent convert overwrote this convert's wire, so the
        // OBS side syncs the winner's head and this poll would
        // otherwise burn the full timeout before failing. The
        // check runs only on the failure path — a read that
        // succeeded without a current commit — and only a
        // successful re-read naming another URL fails: a failed
        // or absent re-read keeps polling. The success path is
        // untouched: a current commit breaks above, before this
        // check, so the wire is never re-read on success.
        if read.is_ok() {
            if let Ok(Some((url, _))) = client.package_scmsync_with_obsinfo(None, project, package)
            {
                if url != expected_scmsync {
                    return Err(GeectlError::new(
                        ErrorKind::InvalidInput,
                        format!(
                            "package {project}/{package} became git-backed while converting (scmsync: {url}); nothing to convert"
                        ),
                    ));
                }
            }
        }
        if Instant::now() >= deadline {
            // The timeout names the last commit the OBS side did
            // sync, when it synced one that is not the pushed
            // head: "never synced" and "synced something else"
            // need different fixes. "Synced something else"
            // splits again: a package wired to another
            // repository, where re-triggering the sync only
            // re-syncs the other repo's head, so its remediation
            // names the orphan repo instead — and a package
            // wired to this repository that synced an unexpected
            // commit, where the fix is re-pushing the head. The
            // last-seen commit alone cannot tell them apart —
            // the fail-fast re-reads may have failed or gone
            // stale — so the arm re-reads the wire once more at
            // timeout time and names the orphan repo only when
            // the wire names another repo.
            let (message, remediation) = match (&last_seen, &last_err) {
                (Some(seen), _) => {
                    let message = format!(
                        "the push landed (head {head}), but the OBS side did not sync it within {} seconds; last synced commit {seen}, not the pushed head",
                        timeout.as_secs()
                    );
                    // The wire is re-checked at timeout time: the
                    // fail-fast re-reads run only on successful
                    // reads, so a foreign wire can reach this arm
                    // when every re-read failed — and a wire that
                    // still names this repo reaches it whenever a
                    // foreign commit landed on the repo mid-poll.
                    // Only a re-read naming another repo earns the
                    // orphan remediation; a wire naming this repo,
                    // no scmsync info at all, or a re-read that
                    // fails means the package synced an unexpected
                    // commit on this repository, so the fix is
                    // re-pushing the head.
                    let wired_elsewhere = matches!(
                        client.package_scmsync_with_obsinfo(None, project, package),
                        Ok(Some((url, _))) if url != expected_scmsync
                    );
                    let remediation = if wired_elsewhere {
                        format!(
                            "the OBS side synced commit {seen}, not the pushed head {head}: the package is wired to another repository; delete the created repository instead of re-triggering the sync"
                        )
                    } else {
                        format!(
                            "the OBS side synced commit {seen}, not the pushed head {head}: the package synced an unexpected commit on this repository; re-push the head and re-trigger the sync with `geectl --live service trigger {project} {package}`"
                        )
                    };
                    (message, remediation)
                }
                (_, Some(last)) => (
                    format!(
                        "the push landed (head {head}), but the OBS side did not sync it within {} seconds; the last sync read failed: {last}",
                        timeout.as_secs()
                    ),
                    format!(
                        "the package is already wired to the repository; re-trigger the sync with `geectl --live service trigger {project} {package}`"
                    ),
                ),
                (_, None) => (
                    format!(
                        "the push landed (head {head}), but the OBS side did not sync it within {} seconds",
                        timeout.as_secs()
                    ),
                    format!(
                        "the package is already wired to the repository; re-trigger the sync with `geectl --live service trigger {project} {package}`"
                    ),
                ),
            };
            return Err(GeectlError::new(ErrorKind::Timeout, message).with_remediation(remediation));
        }
        std::thread::sleep(poll);
    };
    Ok((
        (started.elapsed().as_secs_f64() * 10.0).round() / 10.0,
        synced,
    ))
}

/// Convert an existing OBS package to a git-backed (Gitea)
/// package: create the repo, push the package's source to it,
/// wire the package scmsync to it, and wait for the OBS side to
/// sync the pushed head. The repo is created under the token
/// owner's account, with the package name unless `--repo` says
/// otherwise, and the source lands on `--branch` (`main`). The
/// OBS source stays the sync target: OBS keeps the files,
/// synced from Gitea. In dry-run only the plan is recorded — no
/// server is read — and the result carries the planned values
/// with the outcome fields null. When a step after the repo
/// creation fails, the created repo stays behind, and the error
/// names it: delete it, or re-run with `--repo`.
/// The org side of a convert, resolved in the pre-check
/// before any side effect: the team the devel maintainers land
/// in, and their Gitea logins.
#[derive(Debug)]
struct ConvertOrgSetup {
    team: String,
    members: Vec<String>,
}

/// The `--org` pre-check: the org exists, the caller is an org
/// owner, and every devel maintainer of the converted package
/// maps to a Gitea login. Team creation and member adds are
/// owner rights — a member of an admin team is not an owner —
/// so the check verifies membership in the owner team, not an
/// admin grant. Every refusal names the failure and the fix,
/// and runs before any side effect: the org-missing, not-a-
/// member, and not-an-owner cases are distinguishable, not one
/// generic auth failure.
fn convert_org_precheck(
    client: &ObsClient,
    gitea: &GiteaClient<'_>,
    org: &str,
    project: &str,
    package: &str,
    repo: &str,
    force: bool,
) -> Result<ConvertOrgSetup, GeectlError> {
    let team = format!("{repo}-maintainers");
    if !force {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            format!(
                "converting into organization {org} creates team {team} and grants its members write access to the new repository; pass --force to confirm"
            ),
        ));
    }
    // The team name and its description are derived from the repo
    // name, so they are validated here, before any server read:
    // both fail in `team_create`, after the repo is created.
    validate_convert_org_team(org, repo)?;
    if let Err(err) = gitea.org_get(org) {
        if err.kind() == ErrorKind::NotFound {
            return Err(GeectlError::new(
                ErrorKind::InvalidInput,
                format!(
                    "organization {org} does not exist (or is not visible to the token owner); nothing was created: create the organization first, pass an existing organization, or omit --org for a repository under the token owner's account"
                ),
            ));
        }
        return Err(err);
    }
    let teams = gitea.team_list(org).map_err(|err| {
        if err.kind() == ErrorKind::AuthFailed {
            GeectlError::new(
                ErrorKind::AuthFailed,
                format!(
                    "cannot list the teams of organization {org}: the token owner is not a member of the organization, or the token lacks the organization scope; an organization member must run the conversion"
                ),
            )
        } else {
            err
        }
    })?;
    let owners = match teams
        .iter()
        .find(|t| t.permission == GiteaAccessMode::Owner)
    {
        Some(team) => team,
        None => {
            return Err(GeectlError::new(
                ErrorKind::ServerError,
                format!(
                    "organization {org} has no owner team; the organization is not usable for a shared conversion"
                ),
            ));
        }
    };
    let me = gitea.current_user_login()?;
    let owner_members = gitea.team_list_members(owners.id)?;
    if !owner_members
        .iter()
        .any(|m| m.login.eq_ignore_ascii_case(&me))
    {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            format!(
                "the token owner {me} is not an owner of organization {org}: creating the maintainers team and adding members are owner rights; an organization owner must run the conversion"
            ),
        ));
    }
    // A same-named team is reused only when it grants exactly
    // the scope the conversion creates: refusing here, before
    // any side effect, keeps a team that grants too little or
    // too much from orphaning a repo the error never names. The
    // setup keeps the same check as a backstop against a team
    // changed between the pre-check and the setup.
    let existing = teams.iter().find(|t| t.name.eq_ignore_ascii_case(&team));
    if let Some(existing) = existing {
        if let Some(reason) = team_reuse_refusal(existing) {
            return Err(GeectlError::new(
                ErrorKind::InvalidInput,
                format!(
                    "team {team} already exists in organization {org} and cannot be reused for the conversion: {reason}"
                ),
            ));
        }
    }
    let members = convert_org_maintainers(client, gitea, project, package)?;
    // A reused team may already hold members outside the resolved
    // maintainers: attaching the repo would silently grant them
    // write on it. Refusing here, before the repo is created,
    // names them; the setup re-checks as a backstop against
    // members added between the pre-check and the setup.
    if let Some(existing) = existing {
        let current = gitea.team_list_members(existing.id)?;
        let outsiders: Vec<&str> = current
            .iter()
            .filter(|m| {
                !members
                    .iter()
                    .any(|member| member.eq_ignore_ascii_case(&m.login))
            })
            .map(|m| m.login.as_str())
            .collect();
        if !outsiders.is_empty() {
            return Err(GeectlError::new(
                ErrorKind::InvalidInput,
                format!(
                    "team {team} already exists in organization {org} with members {} who are not maintainers of {project}/{package}: reusing it would grant them write access to the new repository {org}/{repo}; remove them from the team, or convert with a different --repo so a fresh team is created",
                    outsiders.join(", ")
                ),
            ));
        }
    }
    Ok(ConvertOrgSetup { team, members })
}

/// The devel maintainers of the converted package, resolved to
/// Gitea logins: persons with the maintainer role, plus the
/// members of groups with the maintainer role. Every login is
/// verified to exist on Gitea before anything is created — a
/// login with no Gitea account fails closed listing every
/// unmapped name, never silently dropped from the team. A
/// package with no OBS maintainers refuses too: a shared-org
/// repo with nobody to maintain it is a single-owner repo by
/// another name.
fn convert_org_maintainers(
    client: &ObsClient,
    gitea: &GiteaClient<'_>,
    project: &str,
    package: &str,
) -> Result<Vec<String>, GeectlError> {
    let owners = client.owners(project, package)?;
    let mut logins: Vec<String> = Vec::new();
    for owner in &owners {
        for person in owner.persons.iter().filter(|p| p.role == "maintainer") {
            if !logins.iter().any(|l| l.eq_ignore_ascii_case(&person.name)) {
                logins.push(person.name.clone());
            }
        }
        for group in owner.groups.iter().filter(|g| g.role == "maintainer") {
            for member in client.group_members(&group.name)? {
                if !logins.iter().any(|l| l.eq_ignore_ascii_case(&member)) {
                    logins.push(member);
                }
            }
        }
    }
    if logins.is_empty() {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            format!(
                "package {project}/{package} has no OBS maintainers to copy into an organization team; nothing was created"
            ),
        ));
    }
    let mut unmapped: Vec<String> = Vec::new();
    let mut invalid: Vec<String> = Vec::new();
    let mut members: Vec<String> = Vec::new();
    for login in logins {
        match gitea.user_get(&login) {
            Ok(user) => members.push(user.login),
            Err(err) if err.kind() == ErrorKind::NotFound => unmapped.push(login),
            // A login Gitea refuses on charset is not a missing
            // account: it can never be one. It joins the report
            // instead of aborting the loop, so the operator gets
            // the full list in one error.
            Err(err) if err.kind() == ErrorKind::InvalidInput => invalid.push(login),
            Err(err) => return Err(err),
        }
    }
    if !unmapped.is_empty() || !invalid.is_empty() {
        let mut reasons: Vec<String> = Vec::new();
        if !unmapped.is_empty() {
            reasons.push(format!("no Gitea account for {}", unmapped.join(", ")));
        }
        if !invalid.is_empty() {
            reasons.push(format!(
                "invalid Gitea user names: {} (an OBS login Gitea refuses — correct the OBS maintainership to a login Gitea accepts)",
                invalid.join(", ")
            ));
        }
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            format!(
                "cannot copy the maintainers of {project}/{package} into an organization team: {}; nothing was created: create the missing Gitea accounts, or correct the OBS maintainership",
                reasons.join("; ")
            ),
        ));
    }
    Ok(members)
}

/// The description a convert team is created with: the org and
/// repo it maintains. One place, so the pre-check validates the
/// same string the setup sends — a description over the limit
/// fails in `team_create`, after the repo is created.
fn convert_org_team_description(org: &str, repo: &str) -> String {
    format!("Maintainers of {org}/{repo}")
}

/// Validate the derived maintainers-team name and description for
/// an org convert: both are derived from the repo (and org) name,
/// and both fail in `team_create`, after the repo is created.
/// Pure — no server read — so the dry-run path calls it too,
/// instead of planning a team name the live run would refuse.
fn validate_convert_org_team(org: &str, repo: &str) -> Result<(), GeectlError> {
    let team = format!("{repo}-maintainers");
    if let Err(err) = validate_gitea_team_name(&team) {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            format!(
                "{err}; the team name is derived from the repo name ({team}), so pass a shorter --repo"
            ),
        ));
    }
    let description = convert_org_team_description(org, repo);
    if description.chars().count() > GITEA_TEAM_DESCRIPTION_MAX_LEN {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            format!(
                "the maintainers team for repository {org}/{repo} cannot be created: its description is over {GITEA_TEAM_DESCRIPTION_MAX_LEN} characters; pass a shorter --repo or a shorter --org"
            ),
        ));
    }
    Ok(())
}

/// Why a same-named team cannot be reused for the conversion, and
/// how to fix it — when it cannot. The scope the conversion
/// creates is write on the repo code only: no access to every org
/// repo, no repo creation, no admin or owner. A team granting
/// less refuses (the maintainers could not push); a team granting
/// more refuses too (reusing it would hand the maintainers more
/// than the confirmed write). The team list reports `none` for
/// read and write teams alike, so the per-unit grant in
/// `units_map` decides the level — but only admin and owner teams
/// report their level at the top, so an admin or owner level
/// refuses even when the unit grant reads write.
fn team_reuse_refusal(team: &GiteaTeam) -> Option<String> {
    if team.includes_all_repositories {
        return Some(
            "it has access to every repository of the organization; narrow it to the new repository, or rename it"
                .to_string(),
        );
    }
    if team.can_create_org_repo {
        return Some(
            "it can create repositories in the organization; take away repo creation, or rename it"
                .to_string(),
        );
    }
    match team.permission {
        GiteaAccessMode::Admin => {
            return Some(
                "it has admin access; narrow it to write access on the repository code, or rename it"
                    .to_string(),
            );
        }
        GiteaAccessMode::Owner => {
            return Some(
                "it has owner access; narrow it to write access on the repository code, or rename it"
                    .to_string(),
            );
        }
        GiteaAccessMode::Unknown(ref level) => {
            return Some(format!(
                "it reports an unknown access level {level}; narrow it to write access on the repository code, or rename it"
            ));
        }
        _ => {}
    }
    match team.units_map.get("repo.code") {
        Some(GiteaAccessMode::Write) => {}
        Some(GiteaAccessMode::Read) => {
            return Some(
                "it grants only read access to the repository code; grant it write access to the repository, or rename it"
                    .to_string(),
            );
        }
        Some(GiteaAccessMode::Admin) => {
            return Some(
                "it grants admin access to the repository code; narrow it to write access, or rename it"
                    .to_string(),
            );
        }
        Some(GiteaAccessMode::Owner) => {
            return Some(
                "it grants owner access to the repository code; narrow it to write access, or rename it"
                    .to_string(),
            );
        }
        Some(GiteaAccessMode::None) => {
            return Some(
                "it grants no access to the repository code; grant it write access to the repository, or rename it"
                    .to_string(),
            );
        }
        Some(GiteaAccessMode::Unknown(ref level)) => {
            return Some(format!(
                "it grants an unknown access level {level} to the repository code; narrow it to write access, or rename it"
            ));
        }
        None => {
            return Some(
                "it names no grant for the repository code; grant it write access to the repository, or rename it"
                    .to_string(),
            );
        }
    }
    // The created team grants write on every unit it names, so a
    // reused team must match on every unit — pinning only the
    // repo code would let an admin grant on another unit (the
    // wiki, the issues) through. A unit granting nothing (`none`,
    // or absent) is less than the created scope, so it passes.
    for (unit, mode) in &team.units_map {
        match mode {
            GiteaAccessMode::Write | GiteaAccessMode::None => {}
            GiteaAccessMode::Read => {
                return Some(format!(
                    "it grants only read access to {unit}; narrow it to write access on every unit, or rename it"
                ));
            }
            GiteaAccessMode::Admin => {
                return Some(format!(
                    "it grants admin access to {unit}; narrow it to write access on every unit, or rename it"
                ));
            }
            GiteaAccessMode::Owner => {
                return Some(format!(
                    "it grants owner access to {unit}; narrow it to write access on every unit, or rename it"
                ));
            }
            GiteaAccessMode::Unknown(ref level) => {
                return Some(format!(
                    "it grants an unknown access level {level} to {unit}; narrow it to write access on every unit, or rename it"
                ));
            }
        }
    }
    None
}

/// The failure of a team-setup step before the team is resolved:
/// the repo already exists by then, so the error names it and the
/// recovery — a bare server error would orphan it.
fn team_setup_error(team: &str, org: &str, repo: &str, err: &GeectlError) -> GeectlError {
    GeectlError::new(
        err.kind(),
        format!(
            "conversion failed while setting up team {team} for Gitea repository {org}/{repo}: {err}; delete the repository {org}/{repo} and re-run with the same --repo (a re-run with the same --repo retries the team setup; a different --repo creates a second team and leaves the first team as it was)"
        ),
    )
}

/// The failure of a team-setup step after the team is resolved:
/// like `team_setup_error`, plus whether this run created the
/// team, so the operator knows whether to delete it too.
fn team_setup_failure(
    team: &str,
    org: &str,
    repo: &str,
    created: bool,
    err: &GeectlError,
) -> GeectlError {
    GeectlError::new(
        err.kind(),
        format!(
            "conversion failed while setting up team {team} for Gitea repository {org}/{repo}: {err}; {}; or delete the repository and re-run with the same --repo (a re-run with the same --repo reuses an existing team and adds only the missing members; a different --repo creates a second team and leaves the first team as it was)",
            if created {
                format!("delete the repository and the team {team}")
            } else {
                format!("the team {team} already existed before this run")
            },
        ),
    )
}

/// Create (or reuse) the maintainers team for the new repo and
/// attach the repo and the resolved members, and return the
/// team's id, whether this run created it, and the members it
/// holds afterwards. The team is found by name, so a re-run
/// reuses it and adds only the missing members — no duplicate
/// team. The repo attach and member adds need the convert's
/// `--force`: both grant access, and the pre-check already
/// refused a conversion without it. The members are listed
/// before the attach: a reused team may already hold members
/// outside the resolved maintainers, and attaching the repo
/// would silently grant them write on it.
fn convert_org_team_setup(
    gitea: &GiteaClient<'_>,
    org: &str,
    repo: &str,
    setup: &ConvertOrgSetup,
    force: bool,
    dry_run: &DryRun,
) -> Result<(i64, bool, Vec<String>), GeectlError> {
    let teams = gitea
        .team_list(org)
        .map_err(|err| team_setup_error(&setup.team, org, repo, &err))?;
    let (team_id, created) = match teams
        .iter()
        .find(|t| t.name.eq_ignore_ascii_case(&setup.team))
    {
        Some(team) => {
            // A same-named team is reused only when it grants
            // exactly the scope the conversion creates; the
            // pre-check already refused a team that does not, and
            // this is the backstop against a team changed since.
            if let Some(reason) = team_reuse_refusal(team) {
                return Err(GeectlError::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "team {} already exists in organization {org} and cannot be reused for the conversion: {reason}; delete the repository {org}/{repo} and re-run with the same --repo",
                        setup.team
                    ),
                ));
            }
            (team.id, false)
        }
        None => {
            let created = gitea
                .team_create(
                    org,
                    &setup.team,
                    &TeamCreateOptions {
                        description: Some(convert_org_team_description(org, repo)),
                        permission: Some(GiteaAccess::Write),
                        ..Default::default()
                    },
                    force,
                    dry_run,
                )
                .map_err(|err| team_setup_error(&setup.team, org, repo, &err))?
                .ok_or_else(|| {
                    GeectlError::new(
                        ErrorKind::InternalError,
                        format!("Gitea team {} was not created", setup.team),
                    )
                })?;
            (created.id, true)
        }
    };
    // The members are listed before the attach, so a reused team
    // holding members outside the resolved maintainers refuses
    // before the repo is attached to it. The list also skips
    // members already present, so no add runs twice.
    let existing = gitea
        .team_list_members(team_id)
        .map_err(|err| team_setup_failure(&setup.team, org, repo, created, &err))?;
    let outsiders: Vec<&str> = existing
        .iter()
        .filter(|m| {
            !setup
                .members
                .iter()
                .any(|member| member.eq_ignore_ascii_case(&m.login))
        })
        .map(|m| m.login.as_str())
        .collect();
    if !outsiders.is_empty() {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            format!(
                "team {} already exists in organization {org} with members {} who are not among the resolved maintainers: reusing it would grant them write access to the new repository {org}/{repo}; remove them from the team, or convert with a different --repo so a fresh team is created; delete the repository {org}/{repo} and re-run with the same --repo",
                setup.team,
                outsiders.join(", ")
            ),
        ));
    }
    // The attach runs after the team is settled, so a failure
    // here knows whether this run created the team: the error
    // names the exact cleanup, not a guess.
    let attach = (|| -> Result<(), GeectlError> {
        gitea.team_add_repo(team_id, org, repo, force, dry_run)?;
        for member in &setup.members {
            if existing
                .iter()
                .any(|m| m.login.eq_ignore_ascii_case(member))
            {
                continue;
            }
            gitea.team_add_member(team_id, member, force, dry_run)?;
        }
        Ok(())
    })();
    if let Err(err) = attach {
        return Err(team_setup_failure(&setup.team, org, repo, created, &err));
    }
    // The members the team holds now: the members it already had
    // plus the resolved maintainers, in server spelling where the
    // team already had them. The result reports this list, not
    // the resolved one, so the audit sees the team's actual
    // membership rather than the plan.
    let mut members: Vec<String> = existing.iter().map(|m| m.login.clone()).collect();
    for member in &setup.members {
        if !members.iter().any(|m| m.eq_ignore_ascii_case(member)) {
            members.push(member.clone());
        }
    }
    Ok((team_id, created, members))
}

/// The note and recovery for a failure after the repo creation:
/// which team was set up, and what the operator does next. A
/// sync timeout already names its fix (re-trigger the sync): the
/// package is already wired, so deleting the repo or re-running
/// with --repo does not converge — a re-run refuses as already
/// git-backed either way — and the timeout's remediation wins.
/// A became-git-backed failure is the concurrent-convert loser:
/// the package is wired to the winner's repo, so the recovery
/// names the wired repo and the orphan repo to delete, and never
/// suggests the re-run — a re-run refuses as already git-backed.
/// Any other failure keeps the delete/re-run recovery. Pure, so
/// it is unit-testable.
fn convert_push_wire_recovery(
    err: &GeectlError,
    org_team: &Option<(String, Vec<String>, bool)>,
) -> (String, String) {
    let (team_note, recovery) = match org_team {
        Some((team, _, true)) => (
            format!(" and team {team}"),
            format!(
                "delete the repository and the team {team}, or delete the repository and re-run with the same --repo (a different --repo creates a second team and leaves the first team as it was)"
            ),
        ),
        Some((team, _, false)) => (
            format!("; team {team} already existed before this run"),
            "delete the repository and re-run with the same --repo (a different --repo creates a second team and leaves the first team as it was)"
                .to_string(),
        ),
        None => (
            String::new(),
            "delete the repository, or re-run with --repo".to_string(),
        ),
    };
    // The loser of a concurrent convert: the package is wired to
    // the winner's repo, so the re-run half of the generic
    // recovery does not converge — the operator deletes the
    // orphan repo (and the team this run created, when one was
    // created) instead. The wired URL is parsed out of the
    // error's context; when the context carries none, the
    // generic recovery stands rather than a half-named one.
    if err.kind() == ErrorKind::InvalidInput {
        if let Some(url) = became_git_backed_scmsync_url(&err.context) {
            let recovery = match org_team {
                Some((team, _, true)) => format!(
                    "delete the repository and the team {team}; the package is wired to {url}"
                ),
                Some((_, _, false)) => {
                    format!("delete the repository; the package is wired to {url}")
                }
                None => format!("delete your orphan repository; the package is wired to {url}"),
            };
            return (team_note, recovery);
        }
    }
    if err.kind() == ErrorKind::Timeout {
        if let Some(remediation) = err.remediation_opt() {
            return (team_note, remediation.to_string());
        }
    }
    (team_note, recovery)
}

/// The wired scmsync URL in a became-git-backed error's context
/// (`... became git-backed while converting (scmsync: <url>);
/// nothing to convert`), when the context carries one. The
/// recovery names the wired repo, so the loser knows which repo
/// won instead of being told to re-run a convert the package
/// refuses as already git-backed. `None` when the context is
/// not a became-git-backed failure, or its shape drifted — the
/// caller then keeps the generic recovery rather than guessing.
fn became_git_backed_scmsync_url(context: &str) -> Option<&str> {
    let context = context.strip_suffix("; nothing to convert")?;
    context
        .split_once("became git-backed while converting (scmsync: ")
        .map(|(_, url)| url)
}

/// Wrap a failure after the repo creation: the error names the
/// created repo (and the team, when one was set up) and carries
/// the recovery for the failure. The re-wrap keeps the inner
/// error's remediation: without it the JSON `remediation` field
/// falls back to the kind's generic line — for a timed-out
/// convert the generic "retry" line, which does not converge (a
/// retry refuses as already git-backed) — while the working
/// re-trigger command survives only inside the long context
/// string, where a remediation-field-only consumer never looks.
/// In this path only the poll timeout carries a remediation, so
/// the re-wrap carries exactly the timeout fix. Pure, so it is
/// unit-testable.
fn convert_push_wire_wrap_error(
    err: GeectlError,
    org_team: &Option<(String, Vec<String>, bool)>,
    repo: &str,
) -> GeectlError {
    let (team_note, recovery) = convert_push_wire_recovery(&err, org_team);
    let context = format!(
        "conversion failed after creating Gitea repository {repo}{team_note}: {err}; {recovery}"
    );
    err.with_context(context)
}

#[allow(clippy::too_many_arguments)]
fn convert_to_gitea(
    client: &ObsClient,
    gitea: &GiteaClient<'_>,
    project: &str,
    package: &str,
    repo: Option<&str>,
    org: Option<&str>,
    branch: Option<&str>,
    description: Option<&str>,
    scmsync_base: Option<&str>,
    private: bool,
    force: bool,
    dry_run: &DryRun,
) -> Result<(Value, String), GeectlError> {
    for (label, value) in [("project", project), ("package", package)] {
        if !valid_obs_name(value) {
            return Err(GeectlError::new(
                ErrorKind::InvalidInput,
                format!("invalid OBS {label} name: {value:?}"),
            ));
        }
    }
    let repo = repo.unwrap_or(package);
    let branch = branch.unwrap_or("main");
    validate_gitea_name(repo, "repo")?;
    if let Some(org) = org {
        validate_gitea_name(org, "org")?;
    }
    validate_git_branch_name(branch)?;
    // Refused before anything is created: a base with a path or
    // userinfo would be string-concatenated into the scmsync URL.
    let scmsync_base = scmsync_base.map(validate_scmsync_base).transpose()?;
    // The repo the result names: with an org it is `org/repo`,
    // else the bare repo name under the token owner.
    let target = match org {
        Some(org) => format!("{org}/{repo}"),
        None => repo.to_string(),
    };
    // The create line names where the repo lands: the org path
    // when given, else the repo under the token owner's account.
    let create_target = match org {
        Some(org) => format!("{org}/{repo}"),
        None => format!("{repo} under the token owner's account"),
    };
    let description = description
        .map(str::to_string)
        .unwrap_or_else(|| format!("Converted from OBS {project}/{package}"));
    if dry_run.enabled() {
        // The pre-check never runs in dry-run, so the derived
        // team name and description are validated here: without
        // it the plan would name a team the live run refuses.
        if let Some(org) = org {
            validate_convert_org_team(org, repo)?;
        }
        dry_run.note(&format!(
            "would: create Gitea repository {create_target} ({}; default branch {branch})",
            if private { "private" } else { "public" }
        ));
        if let Some(org) = org {
            dry_run.note(&format!(
                "would: create team {repo}-maintainers in organization {org} with write access to the new repository"
            ));
            dry_run.note(&format!(
                "would: copy the maintainers of {project}/{package} into team {repo}-maintainers"
            ));
        }
        dry_run.note(&format!(
            "would: download the source files of {project}/{package}"
        ));
        dry_run.note(&format!(
            "would: commit the source to branch {branch} and push it to the new repository"
        ));
        dry_run.note(&format!(
            "would: set the package scmsync of {project}/{package} to the new repository {target}#{branch}"
        ));
        if let Some(base) = &scmsync_base {
            dry_run.note(&format!(
                "would: the OBS backend fetches the scmsync repo from {base}"
            ));
        }
        dry_run.note("would: wait for the OBS sync to land");
        // The planned team is named in the result, like the live
        // one: the name is derived from the repo, so it needs no
        // server read. The members stay empty — they are only
        // known after the pre-check resolves the OBS maintainers,
        // which a dry-run never runs.
        let planned_team = org.map(|_| format!("{repo}-maintainers"));
        let empty: &[String] = &[];
        let team_arg = planned_team.as_ref().map(|name| (name.as_str(), empty));
        return Ok(convert_to_gitea_result(
            project,
            package,
            &target,
            branch,
            None,
            None,
            None,
            team_arg,
            true,
            Some(dry_run.plan()),
        ));
    }
    // The push authenticates with the Gitea token, so a missing
    // token is refused before any repo is created.
    let token = gitea.bearer_token().ok_or_else(|| {
        GeectlError::new(
            ErrorKind::ConfigError,
            "no Gitea token is configured: the push authenticates with the token header, not a key",
        )
    })?;
    // Refuse an already git-backed package, naming the URL it
    // syncs from. A malformed scmsync record fails closed here
    // instead of reading as "not git-backed".
    let meta = client.package_meta_authenticated(project, package)?;
    if let Some((url, _)) =
        client.package_scmsync_with_obsinfo(meta.scmsync.clone(), project, package)?
    {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            format!(
                "package {project}/{package} is already git-backed (scmsync: {url}); nothing to convert"
            ),
        ));
    }
    // The repo pre-check: with an org the org owns the new repo,
    // else the token owner does. A repo of this name under that
    // owner already existing is a refusal naming it, not a 422
    // from the create. Only a NotFound proceeds — any other read
    // failure fails closed.
    let owner = match org {
        Some(org) => org.to_string(),
        None => gitea.current_user_login()?,
    };
    match gitea.repo_get(&owner, repo) {
        Ok(_) => {
            return Err(GeectlError::new(
                ErrorKind::InvalidInput,
                format!(
                    "Gitea repository {owner}/{repo} already exists; pass --repo to convert into another name"
                ),
            ));
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    // With an org, the pre-check runs before the source
    // download: the org exists, the caller is an org owner, and
    // every devel maintainer maps to a Gitea login. The
    // already-git-backed and repo-exists refusals above run
    // first, so a package with nothing to convert, or a target
    // repo that already exists, refuses before the org reads.
    let org_setup = match org {
        Some(org) => Some(convert_org_precheck(
            client, gitea, org, project, package, repo, force,
        )?),
        None => None,
    };
    // Download the source before creating anything: a linked
    // package's source lives elsewhere, and an empty package has
    // nothing to push. The listing reads the authenticated route:
    // a hidden package 404s on the public one, while the meta
    // read above already proved the caller may see it.
    let listing = client.authed_directory_listing(project, package, &[])?;
    if listing.linkinfo.is_some() || listing.entries.iter().any(|file| file.name == "_link") {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            format!(
                "package {project}/{package} is linked; its source lives in another package and cannot be converted"
            ),
        ));
    }
    let files: Vec<&SourceFile> = listing
        .entries
        .iter()
        .filter(|file| file.name != "_scmsync.obsinfo")
        .collect();
    if files.is_empty() {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            format!("package {project}/{package} has no source files to convert"),
        ));
    }
    // The names are server data: refuse a backslash (a path
    // separator on Windows) and case-insensitive collisions
    // before any name is joined into the workdir — the checkout
    // applies the same check before it downloads.
    let names: Vec<&str> = files.iter().map(|file| file.name.as_str()).collect();
    check_file_names(&names)?;
    let workdir = tempfile::Builder::new()
        .prefix("geectl-convert-")
        .tempdir()
        .map_err(|e| {
            GeectlError::new(
                ErrorKind::InternalError,
                format!("failed to create the conversion work directory: {e}"),
            )
        })?;
    let root = workdir.path();
    // The downloads are pinned to the listing's srcmd5 and each
    // file is md5-verified, like the checkout: a revision landing
    // between the listing and a download must not mix revisions
    // into the pushed snapshot. A listing without a srcmd5 fails
    // closed instead of downloading unpinned. The downloads read
    // the authenticated route, like the listing: a hidden package
    // 404s on the public one. The expand variant is a no-op here
    // — linked packages were refused above, so for a non-linked
    // package it downloads the package's own files.
    let pin = match listing.srcmd5.as_deref() {
        Some(srcmd5) => RevisionSpec::parse(srcmd5).map_err(|_| {
            GeectlError::new(
                ErrorKind::ServerError,
                format!(
                    "the directory listing of {project}/{package} carries an invalid srcmd5: {srcmd5:?}"
                ),
            )
        })?,
        None => {
            return Err(GeectlError::new(
                ErrorKind::ServerError,
                format!(
                    "the directory listing of {project}/{package} carries no srcmd5: cannot pin the conversion downloads to one revision"
                ),
            ));
        }
    };
    for file in &files {
        let dest = root.join(&file.name);
        download_verified(
            client,
            project,
            package,
            &file.name,
            Some(&pin),
            &dest,
            file.md5.as_deref(),
            true,
        )?;
    }
    // Create the repo: the create verifies the response (privacy
    // and default branch) like repo-create does.
    let created = gitea
        .repo_create(
            repo,
            &RepoCreateOptions {
                private,
                description: Some(description.clone()),
                default_branch: Some(branch.to_string()),
                org: org.map(str::to_string),
            },
            dry_run,
        )?
        .ok_or_else(|| {
            GeectlError::new(
                ErrorKind::InternalError,
                format!("Gitea repository {repo} was not created"),
            )
        })?;
    let clone_url = created.clone_url.clone();
    // The team setup runs after the repo is created and before
    // the push: a failure here leaves an empty orphaned repo,
    // which the error names with the team, so the operator knows
    // what to delete. The maintainer mapping is already proven
    // by the pre-check, so the remaining failures here are
    // server errors, not unmapped maintainers.
    let org_team = match (&org, &org_setup) {
        (Some(org), Some(setup)) => {
            // The setup error names the repo, the team, and the
            // exact cleanup; it propagates as written.
            let (_, team_created, members) =
                convert_org_team_setup(gitea, org, repo, setup, force, dry_run)?;
            Some((setup.team.clone(), members, team_created))
        }
        _ => None,
    };
    // Everything after the repo creation is one fallible unit:
    // a failure names the created repo (and the team, when one
    // was set up), so the operator knows what to delete (or
    // re-run with --repo).
    let (head, scmsync_url, lag_secs) = convert_to_gitea_push_and_wire(
        client,
        gitea,
        project,
        package,
        branch,
        &clone_url,
        scmsync_base.as_deref(),
        token,
        root,
        force,
        dry_run,
    )
    .map_err(|err| convert_push_wire_wrap_error(err, &org_team, &created.full_name))?;
    let team = org_team
        .as_ref()
        .map(|(team, members, _)| (team.as_str(), members.as_slice()));
    Ok(convert_to_gitea_result(
        project,
        package,
        &created.full_name,
        branch,
        Some(&head),
        Some(&scmsync_url),
        Some(lag_secs),
        team,
        false,
        None,
    ))
}

/// The `convert-to-gitea` result line: the converted package, the
/// repo and branch, the pushed head, and the sync lag. In
/// dry-run the outcome fields are null and the line names the
/// planned repo, branch, and team.
#[allow(clippy::too_many_arguments)]
fn convert_to_gitea_result(
    project: &str,
    package: &str,
    repo: &str,
    branch: &str,
    head: Option<&str>,
    scmsync_url: Option<&str>,
    sync_lag_secs: Option<f64>,
    team: Option<(&str, &[String])>,
    dry_run: bool,
    plan: Option<Vec<String>>,
) -> (Value, String) {
    let payload = json!({
        "project": project,
        "package": package,
        "git_backed": !dry_run,
        "repo": repo,
        "branch": branch,
        "head": head,
        "scmsync_url": scmsync_url,
        "sync_lag_secs": sync_lag_secs,
        "team": team.map(|(name, _)| name),
        "members": team.map(|(_, members)| members).unwrap_or(&[]),
    });
    let result_line = if dry_run {
        let team_line = match team {
            Some((name, _)) => format!(", team {name}"),
            None => String::new(),
        };
        format!("dry-run: would convert package {package} in project {project} to git-backed {repo} (branch {branch}){team_line}")
    } else {
        let head = head.unwrap_or("?");
        let lag = sync_lag_secs
            .map(|lag| format!(", synced in {lag:.1}s"))
            .unwrap_or_default();
        let team_line = match team {
            Some((name, members)) => format!(", team {name} (members {})", members.join(", ")),
            None => String::new(),
        };
        format!("converted package {package} in project {project} to git-backed {repo}#{branch} (head {head:.12}{lag}){team_line}")
    };
    mutation_result(
        payload,
        format!("project: {project} package: {package}"),
        result_line,
        dry_run,
        plan,
    )
}

/// The `package-scmsync` answer: whether the package is
/// git-backed, the scmsync URL when it is, and the repo and branch
/// the URL tracks. `tracking_branch` is the obsinfo body's
/// `trackingbranch:` line, when the URL came from the fallback:
/// the composed `{url}#{revision}` URL never carries it, and a
/// revision pinning a commit names no branch. A scmsync URL that
/// does not parse is a server error — a malformed record must fail
/// closed, never read as "not git-backed".
fn package_scmsync_payload(
    project: &str,
    package: &str,
    scmsync: Option<&str>,
    tracking_branch: Option<&str>,
) -> Result<(Value, String), GeectlError> {
    let Some(url) = scmsync else {
        let payload = json!({
            "project": project,
            "package": package,
            "git_backed": false,
            "scmsync_url": Value::Null,
            "repo": Value::Null,
            "branch": Value::Null,
        });
        let text = format!("project: {project} package: {package}\ngit_backed: false");
        return Ok((payload, text));
    };
    let parsed = parse_scmsync_url(url).map_err(|_| {
        GeectlError::new(
            ErrorKind::ServerError,
            format!(
                "{project}/{package} carries a scmsync URL that does not parse: {url:?}; refusing to treat it as not git-backed"
            ),
        )
    })?;
    let repo = format!("{}/{}", parsed.owner, parsed.repo);
    // The tracked branch: the fragment when it names a branch, the
    // tracking branch when the fragment pins a commit — the URL's
    // own `trackingbranch` query value first, else the obsinfo
    // body's `trackingbranch:` line, which the fallback path's
    // composed URL never carries. With neither, the package tracks
    // the repo's default branch, which this read does not resolve.
    let branch = match &parsed.branch {
        Some(fragment) if looks_like_commit_sha(fragment) => parsed
            .tracking_branch
            .clone()
            .or_else(|| tracking_branch.map(str::to_string)),
        branch => branch.clone(),
    };
    let payload = json!({
        "project": project,
        "package": package,
        "git_backed": true,
        "scmsync_url": url,
        "repo": repo,
        "branch": branch,
    });
    let mut text = format!(
        "project: {project} package: {package}\ngit_backed: true\nscmsync_url: {url}\nrepo: {repo}"
    );
    if let Some(branch) = &branch {
        text.push_str(&format!("\nbranch: {branch}"));
    }
    Ok((payload, text))
}

fn render_package_matches(term: &str, matches: &[PackageMatch]) -> String {
    if matches.is_empty() {
        return format!("no packages matching '{term}'");
    }
    // Descriptions are long free text and stay JSON-only; titles are
    // short identifiers and stay in the table.
    let rows: Vec<Vec<String>> = matches
        .iter()
        .map(|match_| {
            vec![
                match_.name.clone(),
                match_.project.clone(),
                match_
                    .title
                    .as_deref()
                    .map(strip_terminal_controls_marked)
                    .unwrap_or_else(|| "-".to_string()),
            ]
        })
        .collect();
    render_table(&["NAME", "PROJECT", "TITLE"], &rows)
}

fn render_project_matches(term: &str, matches: &[ProjectMatch]) -> String {
    if matches.is_empty() {
        return format!("no projects matching '{term}'");
    }
    let rows: Vec<Vec<String>> = matches
        .iter()
        .map(|match_| {
            vec![
                match_.name.clone(),
                match_
                    .title
                    .as_deref()
                    .map(strip_terminal_controls_marked)
                    .unwrap_or_else(|| "-".to_string()),
            ]
        })
        .collect();
    render_table(&["NAME", "TITLE"], &rows)
}

/// Render an scmsync project list: the id search carries no title,
/// so the table is names only. A page shorter than the server's
/// total names the shortfall, so a caller paging with
/// `--limit`/`--offset` can see there is more.
fn render_scmsync_projects(term: &str, list: &ScmsyncProjectList) -> String {
    if list.projects.is_empty() {
        if list.matches > 0 {
            return format!(
                "no projects on this page for '{term}' ({} matches in total; use --limit/--offset to page)",
                list.matches
            );
        }
        return format!("no projects matching '{term}'");
    }
    let rows: Vec<Vec<String>> = list
        .projects
        .iter()
        .map(|name| vec![name.clone()])
        .collect();
    let mut text = render_table(&["NAME"], &rows);
    if list.truncated() {
        text.push_str(&format!(
            "\nshowing {} of {} matches (use --limit/--offset to page)",
            list.projects.len(),
            list.matches
        ));
    }
    text
}

/// Render staging projects: one section per project, with the state
/// on the name line and the staged, untracked, and obsolete request
/// lists as tables. A list the read did not ask for is absent, never
/// an empty table; an asked-for list with no requests reads `none`.
fn render_staging_projects(projects: &[StagingProject]) -> String {
    if projects.is_empty() {
        return "no staging projects".to_string();
    }
    let mut sections: Vec<String> = Vec::new();
    for project in projects {
        let mut lines = vec![match &project.state {
            Some(state) => format!("name: {} state: {}", project.name, state),
            None => format!("name: {}", project.name),
        }];
        render_staged_requests(&mut lines, "staged", &project.staged_requests);
        render_staged_requests(&mut lines, "untracked", &project.untracked_requests);
        render_staged_requests(&mut lines, "obsolete", &project.obsolete_requests);
        sections.push(lines.join("\n"));
    }
    sections.join("\n")
}

fn render_staged_requests(
    lines: &mut Vec<String>,
    label: &str,
    requests: &Option<Vec<StagedRequest>>,
) {
    match requests {
        None => {}
        Some(requests) if requests.is_empty() => {
            lines.push(format!("{label}: none"));
        }
        Some(requests) => {
            lines.push(format!("{label}:"));
            let rows: Vec<Vec<String>> = requests
                .iter()
                .map(|request| {
                    vec![
                        request.id.to_string(),
                        request.request_type.clone(),
                        request.creator.clone(),
                        request.state.clone(),
                        request.package.clone().unwrap_or_else(|| "-".to_string()),
                    ]
                })
                .collect();
            lines.push(render_table(
                &["ID", "TYPE", "CREATOR", "STATE", "PACKAGE"],
                &rows,
            ));
        }
    }
}

fn render_owners(owners: &[Owner], verbose: bool) -> String {
    if owners.is_empty() {
        return "no owners".to_string();
    }
    let lines: Vec<String> = owners
        .iter()
        .map(|owner| {
            let persons = if owner.persons.is_empty() {
                "-".to_string()
            } else {
                // Verbose persons render as `login (realname
                // <email>)`; groups keep the role form either way.
                let render_person = if verbose {
                    render_named_role_verbose
                } else {
                    render_named_role
                };
                owner
                    .persons
                    .iter()
                    .map(render_person)
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let groups = if owner.groups.is_empty() {
                "-".to_string()
            } else {
                owner
                    .groups
                    .iter()
                    .map(render_named_role)
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            // An empty root project (the real Container response
            // carries rootproject="") drops out of the head instead
            // of leaving a leading space.
            let head = [
                owner.root_project.as_str(),
                owner.project.as_str(),
                owner.package.as_deref().unwrap_or("-"),
            ]
            .iter()
            .filter(|segment| !segment.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join(" ");
            format!("{head}: persons: {persons}; groups: {groups}")
        })
        .collect();
    lines.join("\n")
}

/// A role as `name (role)`, with ` <email>` when the role carries
/// one (owner searches fill the email in from `whois()`; meta roles
/// carry none).
fn render_named_role(role: &NamedRole) -> String {
    // The name and email are stripped here, leaving a marker where
    // characters were removed, not at the meta parse: meta roles
    // round-trip to the server (a role grant writes the parsed role
    // list back), so stripping at the parse would silently rewrite
    // the stored name. Owner-search roles are stripped at their
    // parse too; this is the defense in depth.
    let name = strip_terminal_controls_marked(&role.name);
    match &role.email {
        Some(email) => format!(
            "{} ({}) <{}>",
            name,
            role.role,
            strip_terminal_controls_marked(email)
        ),
        None => format!("{} ({})", name, role.role),
    }
}

/// A person as `login (realname <email>)` for `--verbose`: the role
/// drops out, and a person with no realname renders without it
/// (`login (<email>)`), never a blank. Without an email there is
/// nothing verbose to show, so the role form stands.
fn render_named_role_verbose(role: &NamedRole) -> String {
    // The name, real name, and email are stripped at the render,
    // leaving a marker where characters were removed — like the
    // role form, the parse keeps them verbatim.
    let name = strip_terminal_controls_marked(&role.name);
    match (&role.realname, &role.email) {
        (Some(realname), Some(email)) => {
            format!(
                "{} ({} <{}>)",
                name,
                strip_terminal_controls_marked(realname),
                strip_terminal_controls_marked(email)
            )
        }
        (None, Some(email)) => format!("{} (<{}>)", name, strip_terminal_controls_marked(email)),
        (_, None) => render_named_role(role),
    }
}

fn render_person(person: &Person) -> String {
    let mut lines = vec![format!("login: {}", person.login)];
    if let Some(email) = &person.email {
        lines.push(format!("email: {}", strip_terminal_controls_marked(email)));
    }
    if let Some(realname) = &person.realname {
        lines.push(format!(
            "realname: {}",
            strip_terminal_controls_marked(realname)
        ));
    }
    lines.push(format!("state: {}", person.state));
    lines.join("\n")
}

fn render_project_diff(packages: &[PackageDiff]) -> String {
    if packages.is_empty() {
        return "no packages".to_string();
    }
    let rows: Vec<Vec<String>> = packages
        .iter()
        .map(|package| {
            vec![
                package.name.clone(),
                package_diff_status(package.status).to_string(),
            ]
        })
        .collect();
    let mut text = render_table(&["NAME", "STATUS"], &rows);
    for package in packages {
        if package.status != PackageDiffStatus::Differs {
            continue;
        }
        text.push_str(&format!("\npackage {}:", package.name));
        for file in &package.files {
            text.push_str(&format!(
                "\nfile: {} ({})\n{}",
                file.filename,
                file_patch_status(file.status),
                file.diff
            ));
        }
        if !package.requests.is_empty() {
            text.push_str(&format!("\nrequests: {}", package.requests.join(", ")));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, Command};
    use crate::obs::remote::parse_spec_version;
    use crate::obs::test_support::{
        basic_credentials, run_test_in_subprocess, FakeHttp, RestoreVar, TestTempDir,
        GITEA_ENV_LOCK, HOME_ENV_LOCK, OBS_ENV_LOCK,
    };
    use crate::obs::BuildFlag;
    use crate::obs::DirectoryListing;
    use clap::Parser;

    fn parse(args: &[&str]) -> RemoteCommand {
        match Cli::parse_from(args).command {
            Some(Command::Remote { command }) => command,
            _ => panic!("expected a remote command, got {:?}", args),
        }
    }

    #[test]
    fn cat_parses_positionals_and_optional_rev() {
        let parsed = parse(&[
            "geectl",
            "remote",
            "cat",
            "openSUSE:Factory",
            "vim",
            "vim.spec",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::Cat {
                project,
                package,
                file,
                rev: None,
            } if project == "openSUSE:Factory" && package == "vim" && file == "vim.spec"
        ));
        let parsed = parse(&[
            "geectl",
            "remote",
            "cat",
            "openSUSE:Factory",
            "vim",
            "vim.spec",
            "--rev",
            "12",
        ]);
        assert!(matches!(parsed, RemoteCommand::Cat { rev: Some(ref r), .. } if r == "12"));
        let parsed = parse(&[
            "geectl",
            "remote",
            "cat",
            "openSUSE:Factory",
            "vim",
            "vim.spec",
            "--rev",
            "0123456789abcdef0123456789abcdef",
        ]);
        assert!(
            matches!(parsed, RemoteCommand::Cat { rev: Some(ref r), .. } if r == "0123456789abcdef0123456789abcdef")
        );
    }

    #[test]
    fn list_files_parses_optional_rev() {
        let parsed = parse(&["geectl", "remote", "list-files", "P", "K"]);
        assert!(matches!(
            parsed,
            RemoteCommand::ListFiles {
                project,
                package,
                rev: None,
                include_deleted: false,
            } if project == "P" && package == "K"
        ));
        let parsed = parse(&["geectl", "remote", "list-files", "P", "K", "--rev", "12"]);
        assert!(matches!(parsed, RemoteCommand::ListFiles { rev: Some(ref r), .. } if r == "12"));
        let parsed = parse(&[
            "geectl",
            "remote",
            "list-files",
            "P",
            "K",
            "--rev",
            "0123456789abcdef0123456789abcdef",
        ]);
        assert!(
            matches!(parsed, RemoteCommand::ListFiles { rev: Some(ref r), .. } if r == "0123456789abcdef0123456789abcdef")
        );
    }

    #[test]
    fn devel_project_parses_optional_target_project() {
        let parsed = parse(&["geectl", "remote", "devel-project", "vim"]);
        assert!(matches!(
            parsed,
            RemoteCommand::DevelProject {
                target_project: None,
                ..
            }
        ));
        let parsed = parse(&[
            "geectl",
            "remote",
            "devel-project",
            "vim",
            "--target-project",
            "test:factory",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::DevelProject {
                target_project: Some(ref target),
                ..
            } if target == "test:factory"
        ));
    }

    #[test]
    fn versions_parses_package() {
        let parsed = parse(&["geectl", "remote", "versions", "vim"]);
        assert!(matches!(
            parsed,
            RemoteCommand::Versions { package } if package == "vim"
        ));
    }

    #[test]
    fn list_files_parses_include_deleted() {
        let parsed = parse(&["geectl", "remote", "list-files", "P", "K"]);
        assert!(matches!(
            parsed,
            RemoteCommand::ListFiles {
                include_deleted: false,
                ..
            }
        ));
        let parsed = parse(&[
            "geectl",
            "remote",
            "list-files",
            "P",
            "K",
            "--include-deleted",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::ListFiles {
                include_deleted: true,
                ..
            }
        ));
    }

    // The CLI parse in an unoptimized build needs ~1.5 MiB of stack
    // (the production binary runs on a 32 MiB thread for the same
    // reason, see main); the Windows test thread carries 2 MiB, and
    // this test's deepest parse paths exceed it once another global
    // flag is added. Run the body on a thread with an explicit stack
    // instead; a panic resumes on the test thread so the failure
    // still reports at its own site.
    #[test]
    fn list_commands_parse_positionals() {
        let child = std::thread::Builder::new()
            .stack_size(8 * 1024 * 1024)
            .spawn(list_commands_parse_positionals_inner)
            .unwrap();
        match child.join() {
            Ok(()) => (),
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }

    fn list_commands_parse_positionals_inner() {
        assert!(matches!(
            parse(&["geectl", "remote", "list-files", "P", "K"]),
            RemoteCommand::ListFiles { .. }
        ));
        assert!(matches!(
            parse(&["geectl", "remote", "list-packages", "P"]),
            RemoteCommand::ListPackages { .. }
        ));
        assert!(matches!(
            parse(&["geectl", "remote", "devel-packages", "P"]),
            RemoteCommand::DevelPackages { .. }
        ));
        assert!(matches!(
            parse(&["geectl", "remote", "package-log", "P", "K"]),
            RemoteCommand::PackageLog { range: None, .. }
        ));
        let parsed = parse(&[
            "geectl",
            "remote",
            "package-log",
            "P",
            "K",
            "--range",
            "1:3",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::PackageLog {
                range: Some(range),
                ..
            } if range == "1:3"
        ));
        let parsed = parse(&[
            "geectl",
            "remote",
            "package-log",
            "P",
            "K",
            "--range",
            "1:3",
            "--limit",
            "2",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::PackageLog {
                range: Some(range),
                limit: Some(2),
                ..
            } if range == "1:3"
        ));
        assert!(matches!(
            parse(&["geectl", "remote", "revision-patch", "P", "K", "7"]),
            RemoteCommand::RevisionPatch { rev: 7, .. }
        ));
        assert!(matches!(
            parse(&["geectl", "remote", "project-meta", "P"]),
            RemoteCommand::ProjectMeta { .. }
        ));
        assert!(matches!(
            parse(&["geectl", "remote", "package-meta", "P", "K"]),
            RemoteCommand::PackageMeta { .. }
        ));
        assert!(matches!(
            parse(&["geectl", "remote", "package-scmsync", "P", "K"]),
            RemoteCommand::PackageScmsync { .. }
        ));
        assert!(matches!(
            parse(&["geectl", "remote", "search-packages", "vim"]),
            RemoteCommand::SearchPackages { exact: false, .. }
        ));
        assert!(matches!(
            parse(&["geectl", "remote", "search-packages", "vim", "--exact"]),
            RemoteCommand::SearchPackages { exact: true, .. }
        ));
        assert!(matches!(
            parse(&[
                "geectl",
                "remote",
                "search-packages",
                "--devel-project",
                "devel:languages:python"
            ]),
            RemoteCommand::SearchPackages {
                term: None,
                exact: false,
                devel_project: Some(_),
            }
        ));
        assert!(matches!(
            parse(&[
                "geectl",
                "remote",
                "search-packages",
                "vim",
                "--devel-project",
                "devel:languages:python"
            ]),
            RemoteCommand::SearchPackages {
                term: Some(_),
                exact: false,
                devel_project: Some(_),
            }
        ));
        assert!(matches!(
            parse(&["geectl", "remote", "search-projects", "openSUSE"]),
            RemoteCommand::SearchProjects { exact: false, .. }
        ));
        assert!(matches!(
            parse(&["geectl", "remote", "search-projects", "openSUSE", "--exact"]),
            RemoteCommand::SearchProjects { exact: true, .. }
        ));
        assert!(matches!(
            parse(&["geectl", "remote", "owners", "P", "K"]),
            RemoteCommand::Owners { .. }
        ));
        assert!(matches!(
            parse(&["geectl", "remote", "owners-for-binary", "vim"]),
            RemoteCommand::OwnersForBinary { .. }
        ));
        assert!(matches!(
            parse(&["geectl", "remote", "owners-for-package", "vim"]),
            RemoteCommand::OwnersForPackage { .. }
        ));
        assert!(matches!(
            parse(&["geectl", "remote", "owners", "P", "K", "--verbose"]),
            RemoteCommand::Owners { verbose: true, .. }
        ));
        assert!(matches!(
            parse(&["geectl", "remote", "owners-for-binary", "vim", "--verbose"]),
            RemoteCommand::OwnersForBinary { verbose: true, .. }
        ));
        assert!(matches!(
            parse(&["geectl", "remote", "owners-for-package", "vim", "--verbose"]),
            RemoteCommand::OwnersForPackage { verbose: true, .. }
        ));
        assert!(matches!(
            parse(&["geectl", "remote", "maintainers", "P", "K"]),
            RemoteCommand::Maintainers { .. }
        ));
        assert!(matches!(
            parse(&["geectl", "remote", "maintainers-union", "P", "K"]),
            RemoteCommand::MaintainersUnion { .. }
        ));
        match parse(&["geectl", "remote", "whois", "alice"]) {
            RemoteCommand::Whois { login } => {
                assert_eq!(login.as_deref(), Some("alice"));
            }
            _ => panic!("wrong variant"),
        }
        match parse(&["geectl", "remote", "whois"]) {
            RemoteCommand::Whois { login } => assert_eq!(login, None),
            _ => panic!("wrong variant"),
        }
        match parse(&["geectl", "remote", "whoami", "alice"]) {
            RemoteCommand::Whois { login } => {
                assert_eq!(login.as_deref(), Some("alice"));
            }
            _ => panic!("wrong variant"),
        }
        match parse(&["geectl", "remote", "whoami"]) {
            RemoteCommand::Whois { login } => assert_eq!(login, None),
            _ => panic!("wrong variant"),
        }
        match parse(&["geectl", "remote", "group-members", "reviewers"]) {
            RemoteCommand::GroupMembers { group } => assert_eq!(group, "reviewers"),
            _ => panic!("wrong variant"),
        }
        assert!(matches!(
            parse(&["geectl", "remote", "link-target", "P", "K"]),
            RemoteCommand::LinkTarget { .. }
        ));
        assert!(matches!(
            parse(&["geectl", "remote", "devel-project", "vim"]),
            RemoteCommand::DevelProject { .. }
        ));
    }

    #[test]
    fn expand_link_parses_optional_rev() {
        let parsed = parse(&["geectl", "remote", "expand-link", "P", "K"]);
        assert!(matches!(
            parsed,
            RemoteCommand::ExpandLink {
                project,
                package,
                rev: None,
            } if project == "P" && package == "K"
        ));
        let parsed = parse(&["geectl", "remote", "expand-link", "P", "K", "--rev", "12"]);
        assert!(matches!(parsed, RemoteCommand::ExpandLink { rev: Some(ref r), .. } if r == "12"));
    }

    #[test]
    fn resolve_whois_login_prefers_the_given_login() {
        let resolved = resolve_whois_login(
            &Some("alice".to_string()),
            &Credentials::Basic {
                username: "bob".to_string(),
                password: "secret".to_string(),
            },
        )
        .unwrap();
        assert_eq!(resolved, "alice");
    }

    #[test]
    fn resolve_whois_login_defaults_to_the_authenticated_user() {
        let resolved = resolve_whois_login(
            &None,
            &Credentials::Basic {
                username: "bob".to_string(),
                password: "secret".to_string(),
            },
        )
        .unwrap();
        assert_eq!(resolved, "bob");
    }

    #[test]
    fn group_members_result_renders_one_login_per_line() {
        let (payload, text) =
            group_members_result("reviewers", &["alice".to_string(), "bob".to_string()]);
        assert_eq!(payload["group"], json!("reviewers"));
        assert_eq!(payload["members"], json!(["alice", "bob"]));
        assert_eq!(text, "group: reviewers\nalice\nbob");
    }

    #[test]
    fn group_members_result_strips_terminal_controls_from_logins() {
        // Logins are server strings: the JSON arm carries them
        // verbatim, while the text render strips escape sequences
        // and flattens newlines so one login cannot inject a line.
        let (payload, text) = group_members_result(
            "reviewers",
            &[
                "a\u{1b}[2Jlice\u{7}".to_string(),
                "b\u{202e}ob\nforged".to_string(),
            ],
        );
        assert_eq!(
            payload["members"],
            json!(["a\u{1b}[2Jlice\u{7}", "b\u{202e}ob\nforged"])
        );
        assert!(!text.contains('\u{1b}'), "text: {text}");
        assert!(!text.contains('\u{202e}'), "text: {text}");
        assert!(!text.contains('\u{7}'), "text: {text}");
        assert_eq!(text, "group: reviewers\na…[2Jlice…\nb…ob forged");
    }

    #[test]
    fn group_members_result_empty_is_no_members() {
        let (payload, text) = group_members_result("reviewers", &[]);
        assert_eq!(payload["members"], json!([]));
        assert_eq!(text, "group: reviewers\nno members");
    }

    #[test]
    fn resolve_whois_login_fails_closed_without_a_username() {
        for credentials in [
            Credentials::None,
            Credentials::Bearer {
                token: "token".to_string(),
            },
            Credentials::SshKey {
                path: std::path::PathBuf::from("/x"),
            },
        ] {
            let err = resolve_whois_login(&None, &credentials).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::ConfigError);
        }
    }

    #[test]
    fn project_diff_parses_repeatable_filters_and_flag() {
        let parsed = parse(&[
            "geectl",
            "remote",
            "project-diff",
            "OLD",
            "NEW",
            "--include",
            "vim",
            "--include",
            "curl",
            "--exclude",
            "kernel",
            "--annotate-requests",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::ProjectDiff {
                include,
                exclude,
                annotate_requests: true,
                ..
            } if include == vec!["vim", "curl"] && exclude == vec!["kernel"]
        ));
    }

    #[test]
    fn new_remote_commands_parse() {
        assert!(matches!(
            parse(&["geectl", "remote", "list-projects"]),
            RemoteCommand::ListProjects
        ));
        assert!(matches!(
            parse(&[
                "geectl",
                "remote",
                "diff-packages",
                "OLD",
                "vim",
                "NEW",
                "vim"
            ]),
            RemoteCommand::DiffPackages { .. }
        ));
        let parsed = parse(&[
            "geectl",
            "remote",
            "repo-add",
            "P",
            "standard",
            "--arch",
            "x86_64",
            "--arch",
            "aarch64",
            "--path",
            "openSUSE:Factory/standard",
            "--disable-publish",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::RepoAdd {
                arch,
                path,
                disable_publish: true,
                ..
            } if arch == vec!["x86_64", "aarch64"]
                && path == vec!["openSUSE:Factory/standard"]
        ));
        assert!(matches!(
            parse(&["geectl", "remote", "repo-remove", "P", "standard"]),
            RemoteCommand::RepoRemove { .. }
        ));
        assert!(matches!(
            parse(&["geectl", "remote", "repo-disable", "P", "K", "standard"]),
            RemoteCommand::RepoDisable { .. }
        ));
        assert!(matches!(
            parse(&["geectl", "remote", "repo-enable", "P", "K", "standard"]),
            RemoteCommand::RepoEnable { .. }
        ));
    }

    #[test]
    fn upload_file_parses_from_and_binary() {
        let parsed = parse(&[
            "geectl",
            "remote",
            "upload-file",
            "P",
            "K",
            "vim.spec",
            "--from",
            "vim.spec",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::UploadFile {
                from,
                binary: false,
                ..
            } if from.as_os_str() == std::ffi::OsStr::new("vim.spec")
        ));
        let parsed = parse(&[
            "geectl",
            "remote",
            "upload-file",
            "P",
            "K",
            "vim.spec",
            "--from",
            "vim.spec",
            "--binary",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::UploadFile { binary: true, .. }
        ));
        assert!(
            Cli::try_parse_from(["geectl", "remote", "upload-file", "P", "K", "vim.spec"]).is_err()
        );
    }

    #[test]
    fn upload_file_accepts_force() {
        let parsed = parse(&[
            "geectl",
            "remote",
            "upload-file",
            "P",
            "K",
            "vim.spec",
            "--from",
            "vim.spec",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::UploadFile { force: false, .. }
        ));
        let parsed = parse(&[
            "geectl",
            "remote",
            "upload-file",
            "P",
            "K",
            "vim.spec",
            "--from",
            "vim.spec",
            "--force",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::UploadFile { force: true, .. }
        ));
    }

    #[test]
    fn upload_file_result_carries_revision_in_both_formats() {
        let (payload, text) = upload_file_result("P", "K", "vim.spec", Some(7), false, None);
        assert_eq!(payload["project"], "P");
        assert_eq!(payload["package"], "K");
        assert_eq!(payload["file"], "vim.spec");
        assert_eq!(payload["rev"], 7);
        assert_eq!(payload["dry_run"], false);
        assert_eq!(
            text,
            "project: P package: K file: vim.spec\ndry_run: false\nuploaded file vim.spec to project P package K (revision 7)"
        );
        let (payload, text) = upload_file_result(
            "P",
            "K",
            "vim.spec",
            None,
            true,
            Some(vec!["[dry-run] would: upload file P/K/vim.spec".to_string()]),
        );
        assert_eq!(payload["rev"], Value::Null);
        assert_eq!(payload["dry_run"], true);
        assert_eq!(
            payload["plan"][0],
            "[dry-run] would: upload file P/K/vim.spec"
        );
        assert_eq!(
            text,
            "project: P package: K file: vim.spec\ndry_run: true\ndry-run: would upload file vim.spec to project P package K\n[dry-run] would: upload file P/K/vim.spec"
        );
    }

    #[test]
    fn create_project_parses_title_and_description() {
        let parsed = parse(&[
            "geectl",
            "remote",
            "create-project",
            "home:alice",
            "--title",
            "Alice",
            "--description",
            "Alice's project",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::CreateProject {
                title,
                description,
                ..
            } if title == "Alice" && description == "Alice's project"
        ));
        assert!(Cli::try_parse_from(["geectl", "remote", "create-project", "home:alice"]).is_err());
        assert!(Cli::try_parse_from([
            "geectl",
            "remote",
            "create-project",
            "home:alice",
            "--title",
            "Alice"
        ])
        .is_err());
    }

    #[test]
    fn create_project_result_carries_title_in_both_formats() {
        let (payload, text) = create_project_result(
            "home:alice",
            "Alice",
            "A very long description",
            false,
            None,
        );
        assert_eq!(payload["project"], "home:alice");
        assert_eq!(payload["title"], "Alice");
        assert_eq!(payload["description"], "A very long description");
        assert_eq!(payload["dry_run"], false);
        assert!(!text.contains("A very long description"));
        assert_eq!(
            text,
            "project: home:alice\ndry_run: false\ncreated project home:alice (title: Alice)"
        );
        let (payload, text) = create_project_result(
            "home:alice",
            "Alice",
            "A very long description",
            true,
            Some(vec![
                "[dry-run] would: create project home:alice".to_string()
            ]),
        );
        assert_eq!(payload["dry_run"], true);
        assert_eq!(
            payload["plan"][0],
            "[dry-run] would: create project home:alice"
        );
        assert_eq!(
            text,
            "project: home:alice\ndry_run: true\ndry-run: would create project home:alice (title: Alice)\n[dry-run] would: create project home:alice"
        );
    }

    #[test]
    fn create_package_parses_title_description_and_options() {
        let parsed = parse(&[
            "geectl",
            "remote",
            "create-package",
            "P",
            "K",
            "--title",
            "Vi",
            "--description",
            "Vi IMproved",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::CreatePackage {
                scmsync: None,
                force: false,
                ..
            }
        ));
        let parsed = parse(&[
            "geectl",
            "remote",
            "create-package",
            "P",
            "K",
            "--title",
            "Vi",
            "--description",
            "Vi IMproved",
            "--scmsync",
            "https://example.com/vim#main",
            "--force",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::CreatePackage {
                scmsync: Some(scmsync),
                force: true,
                ..
            } if scmsync == "https://example.com/vim#main"
        ));
        assert!(Cli::try_parse_from(["geectl", "remote", "create-package", "P", "K"]).is_err());
    }

    #[test]
    fn create_token_parses_operation_and_scope_flags() {
        let parsed = parse(&[
            "geectl",
            "remote",
            "create-token",
            "--operation",
            "rebuild",
            "--project",
            "test:factory",
            "--package",
            "test-pkgA",
            "--description",
            "nightly rebuild",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::CreateToken {
                operation: TokenOperation::Rebuild,
                project: Some(project),
                package: Some(package),
                description: Some(description),
                scm_token: None,
            } if project == "test:factory" && package == "test-pkgA" && description == "nightly rebuild"
        ));
        let parsed = parse(&[
            "geectl",
            "remote",
            "create-token",
            "--operation",
            "runservice",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::CreateToken {
                operation: TokenOperation::Runservice,
                project: None,
                package: None,
                description: None,
                scm_token: None,
            }
        ));
        let parsed = parse(&[
            "geectl",
            "remote",
            "create-token",
            "--operation",
            "workflow",
            "--scm-token",
            "ghp_scm_pat",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::CreateToken {
                operation: TokenOperation::Workflow,
                project: None,
                package: None,
                description: None,
                scm_token: Some(token),
            } if token == "ghp_scm_pat"
        ));
        assert!(
            Cli::try_parse_from(["geectl", "remote", "create-token", "--operation", "bogus"])
                .is_err()
        );
        assert!(Cli::try_parse_from(["geectl", "remote", "create-token"]).is_err());
    }

    #[test]
    fn list_tokens_and_delete_token_parse() {
        let parsed = parse(&["geectl", "remote", "list-tokens"]);
        assert!(matches!(parsed, RemoteCommand::ListTokens));
        let parsed = parse(&["geectl", "remote", "delete-token", "42"]);
        assert!(matches!(parsed, RemoteCommand::DeleteToken { id: 42 }));
        assert!(Cli::try_parse_from(["geectl", "remote", "delete-token"]).is_err());
        assert!(Cli::try_parse_from(["geectl", "remote", "delete-token", "nope"]).is_err());
    }

    #[test]
    fn create_package_result_carries_scmsync_in_both_formats() {
        let (payload, text) = create_package_result(
            "P",
            "K",
            "Vi",
            "A very long description",
            &CreatePackageOptions {
                scmsync: Some("https://example.com/vim#main".to_string()),
                force: true,
            },
            false,
            None,
        );
        assert_eq!(payload["project"], "P");
        assert_eq!(payload["package"], "K");
        assert_eq!(payload["title"], "Vi");
        assert_eq!(payload["description"], "A very long description");
        assert_eq!(payload["scmsync"], "https://example.com/vim#main");
        assert_eq!(payload["force"], true);
        assert_eq!(payload["dry_run"], false);
        assert!(!text.contains("A very long description"));
        assert!(!text.contains("force"));
        assert_eq!(
            text,
            "project: P package: K\ndry_run: false\ncreated package K in project P (title: Vi; scmsync: https://example.com/vim#main)"
        );
        let (payload, text) = create_package_result(
            "P",
            "K",
            "Vi",
            "A very long description",
            &CreatePackageOptions::default(),
            true,
            Some(vec!["[dry-run] would: create package P/K".to_string()]),
        );
        assert_eq!(payload["scmsync"], Value::Null);
        assert_eq!(payload["force"], false);
        assert_eq!(payload["dry_run"], true);
        assert_eq!(payload["plan"][0], "[dry-run] would: create package P/K");
        assert_eq!(
            text,
            "project: P package: K\ndry_run: true\ndry-run: would create package K in project P (title: Vi)\n[dry-run] would: create package P/K"
        );
    }

    #[test]
    fn create_token_result_omits_scm_token_from_payload_and_text() {
        let created = CreatedToken {
            id: 9,
            token: "s3cr3t-token".to_string(),
            operation: TokenOperation::Workflow,
            project: None,
            package: None,
            description: None,
        };
        let options = CreateTokenOptions {
            operation: TokenOperation::Workflow,
            scm_token: Some("ghp_scm_pat".to_string()),
            ..CreateTokenOptions::default()
        };
        let (payload, text) = create_token_result(&options, Some(&created), false, None);
        assert_eq!(payload.get("scm_token"), None);
        assert!(!text.contains("ghp_scm_pat"));
        assert_eq!(payload["operation"], "workflow");
    }

    fn scm_lookup(
        map: &std::collections::HashMap<String, String>,
    ) -> impl Fn(&str) -> Option<String> + '_ {
        move |name| map.get(name).cloned()
    }

    fn scm_reader(
        map: &std::collections::HashMap<std::path::PathBuf, String>,
    ) -> impl Fn(&std::path::Path) -> std::io::Result<String> + '_ {
        move |path| {
            map.get(path)
                .cloned()
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no such file"))
        }
    }

    #[test]
    fn effective_scm_token_flag_wins_over_env() {
        let map =
            std::collections::HashMap::from([(SCM_TOKEN_VAR.to_string(), "env-pat".to_string())]);
        let files = std::collections::HashMap::new();
        let token = effective_scm_token(
            Some("flag-pat".to_string()),
            &scm_lookup(&map),
            &scm_reader(&files),
        )
        .unwrap();
        assert_eq!(token.as_deref(), Some("flag-pat"));
    }

    #[test]
    fn effective_scm_token_env_var_supplies_it() {
        let map =
            std::collections::HashMap::from([(SCM_TOKEN_VAR.to_string(), "env-pat".to_string())]);
        let files = std::collections::HashMap::new();
        let token = effective_scm_token(None, &scm_lookup(&map), &scm_reader(&files)).unwrap();
        assert_eq!(token.as_deref(), Some("env-pat"));
    }

    #[test]
    fn effective_scm_token_file_var_supplies_it() {
        let map = std::collections::HashMap::from([(
            SCM_TOKEN_FILE_VAR.to_string(),
            "/run/secrets/scm-token".to_string(),
        )]);
        let files = std::collections::HashMap::from([(
            std::path::PathBuf::from("/run/secrets/scm-token"),
            "file-pat\n".to_string(),
        )]);
        let token = effective_scm_token(None, &scm_lookup(&map), &scm_reader(&files)).unwrap();
        assert_eq!(token.as_deref(), Some("file-pat"));
    }

    #[test]
    fn effective_scm_token_both_env_sources_is_config_error() {
        let map = std::collections::HashMap::from([
            (SCM_TOKEN_VAR.to_string(), "env-pat".to_string()),
            (
                SCM_TOKEN_FILE_VAR.to_string(),
                "/run/secrets/scm-token".to_string(),
            ),
        ]);
        let files = std::collections::HashMap::new();
        let err = effective_scm_token(None, &scm_lookup(&map), &scm_reader(&files)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ConfigError);
    }

    #[test]
    fn effective_scm_token_unconfigured_is_none() {
        let map = std::collections::HashMap::new();
        let files = std::collections::HashMap::new();
        let token = effective_scm_token(None, &scm_lookup(&map), &scm_reader(&files)).unwrap();
        assert_eq!(token, None);
    }

    #[test]
    fn create_token_result_carries_id_and_secret_in_both_formats() {
        let created = CreatedToken {
            id: 1,
            token: "s3cr3t-token".to_string(),
            operation: TokenOperation::Rebuild,
            project: Some("test:factory".to_string()),
            package: Some("test-pkgA".to_string()),
            description: Some("nightly rebuild".to_string()),
        };
        let options = CreateTokenOptions {
            operation: TokenOperation::Rebuild,
            project: Some("test:factory".to_string()),
            package: Some("test-pkgA".to_string()),
            description: Some("nightly rebuild".to_string()),
            scm_token: None,
        };
        let (payload, text) = create_token_result(&options, Some(&created), false, None);
        assert_eq!(payload["operation"], "rebuild");
        assert_eq!(payload["project"], "test:factory");
        assert_eq!(payload["package"], "test-pkgA");
        assert_eq!(payload["description"], "nightly rebuild");
        assert_eq!(payload["id"], 1);
        assert_eq!(payload["token"], "s3cr3t-token");
        assert_eq!(payload["dry_run"], false);
        assert_eq!(
            text,
            "operation: rebuild project: test:factory package: test-pkgA\ndry_run: false\ncreated rebuild token 1 for package test-pkgA in project test:factory\ntoken: s3cr3t-token"
        );
        let (payload, text) = create_token_result(
            &CreateTokenOptions {
                operation: TokenOperation::Runservice,
                ..CreateTokenOptions::default()
            },
            None,
            true,
            Some(vec!["[dry-run] would: create runservice token".to_string()]),
        );
        assert_eq!(payload["operation"], "runservice");
        assert_eq!(payload["project"], Value::Null);
        assert_eq!(payload["package"], Value::Null);
        assert_eq!(payload["description"], Value::Null);
        assert_eq!(payload["id"], Value::Null);
        assert_eq!(payload["token"], Value::Null);
        assert_eq!(payload["dry_run"], true);
        assert_eq!(
            payload["plan"][0],
            "[dry-run] would: create runservice token"
        );
        assert_eq!(
            text,
            "operation: runservice\ndry_run: true\ndry-run: would create runservice token\n[dry-run] would: create runservice token"
        );
    }

    #[test]
    fn list_tokens_result_renders_table_or_empty_line() {
        let tokens = vec![
            TokenEntry {
                id: 12795,
                token: "ybtQ9GiEPCyhqQbjaXpYzjzX".to_string(),
                kind: "token".to_string(),
                description: None,
                enabled: true,
                triggered_at: None,
                project: None,
                package: None,
            },
            TokenEntry {
                id: 3,
                token: "s3cr3t".to_string(),
                kind: "runservice".to_string(),
                description: Some("nightly".to_string()),
                enabled: false,
                triggered_at: Some("2026-11-20T10:00:00Z".to_string()),
                project: Some("home:scarabeus_iv".to_string()),
                package: Some("geectl".to_string()),
            },
        ];
        let (payload, text) = list_tokens_result(tokens);
        assert_eq!(payload["tokens"].as_array().unwrap().len(), 2);
        assert_eq!(payload["tokens"][0]["id"], 12795);
        assert_eq!(payload["tokens"][0]["token"], "ybtQ9GiEPCyhqQbjaXpYzjzX");
        assert_eq!(payload["tokens"][1]["kind"], "runservice");
        assert!(text.contains("12795"));
        assert!(text.contains("ybtQ9GiEPCyhqQbjaXpYzjzX"));
        assert!(text.contains("nightly"));
        assert!(text.contains("home:scarabeus_iv"));
        let (payload, text) = list_tokens_result(Vec::new());
        assert_eq!(payload["tokens"].as_array().unwrap().len(), 0);
        assert_eq!(text, "no tokens");
    }

    #[test]
    fn delete_token_result_states_the_deletion_in_both_formats() {
        let (payload, text) = delete_token_result(42, false, None);
        assert_eq!(payload["id"], 42);
        assert_eq!(payload["dry_run"], false);
        assert_eq!(text, "token: 42\ndry_run: false\ndeleted token 42");
        let (payload, text) = delete_token_result(
            42,
            true,
            Some(vec!["[dry-run] would: delete token 42".to_string()]),
        );
        assert_eq!(payload["id"], 42);
        assert_eq!(payload["dry_run"], true);
        assert_eq!(payload["plan"][0], "[dry-run] would: delete token 42");
        assert_eq!(
            text,
            "token: 42\ndry_run: true\ndry-run: would delete token 42\n[dry-run] would: delete token 42"
        );
    }

    #[test]
    fn delete_package_parses_force() {
        let parsed = parse(&["geectl", "remote", "delete-package", "P", "K"]);
        assert!(matches!(
            parsed,
            RemoteCommand::DeletePackage { force: false, .. }
        ));
        let parsed = parse(&["geectl", "remote", "delete-package", "P", "K", "--force"]);
        assert!(matches!(
            parsed,
            RemoteCommand::DeletePackage { force: true, .. }
        ));
    }

    #[test]
    fn delete_package_parses_message() {
        let parsed = parse(&[
            "geectl",
            "remote",
            "delete-package",
            "P",
            "K",
            "--comment",
            "cleanup",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::DeletePackage {
                message: Some(message),
                ..
            } if message == "cleanup"
        ));
    }

    #[test]
    fn delete_link_parses_project_and_package() {
        let parsed = parse(&["geectl", "remote", "delete-link", "P", "K"]);
        assert!(matches!(
            parsed,
            RemoteCommand::DeleteLink { project, package }
                if project == "P" && package == "K"
        ));
    }

    #[test]
    fn delete_link_result_carries_coordinates_in_both_formats() {
        let (payload, text) = delete_link_result(
            "P",
            "K",
            true,
            Some(vec!["[dry-run] would: delete link of P/K".to_string()]),
        );
        assert_eq!(payload["project"], "P");
        assert_eq!(payload["package"], "K");
        assert_eq!(payload["dry_run"], true);
        assert_eq!(payload["plan"][0], "[dry-run] would: delete link of P/K");
        assert_eq!(
            text,
            "project: P package: K\ndry_run: true\ndry-run: would delete link of package K from project P\n[dry-run] would: delete link of P/K"
        );
        let (payload, text) = delete_link_result("P", "K", false, None);
        assert_eq!(payload["dry_run"], false);
        assert_eq!(
            text,
            "project: P package: K\ndry_run: false\ndeleted link of package K from project P"
        );
    }

    #[test]
    fn delete_file_parses_project_package_and_file() {
        let parsed = parse(&["geectl", "remote", "delete-file", "P", "K", "foo.spec"]);
        assert!(matches!(
            parsed,
            RemoteCommand::DeleteFile {
                project,
                package,
                file,
                force: false,
                ..
            } if project == "P" && package == "K" && file == "foo.spec"
        ));
        let parsed = parse(&[
            "geectl",
            "remote",
            "delete-file",
            "P",
            "K",
            "foo.spec",
            "--force",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::DeleteFile { force: true, .. }
        ));
    }

    #[test]
    fn delete_file_result_carries_coordinates_in_both_formats() {
        let (payload, text) = delete_file_result(
            "P",
            "K",
            "foo.spec",
            true,
            Some(vec!["[dry-run] would: delete file P/K/foo.spec".to_string()]),
        );
        assert_eq!(payload["project"], "P");
        assert_eq!(payload["package"], "K");
        assert_eq!(payload["file"], "foo.spec");
        assert_eq!(payload["dry_run"], true);
        assert_eq!(
            payload["plan"][0],
            "[dry-run] would: delete file P/K/foo.spec"
        );
        assert_eq!(
            text,
            "project: P package: K file: foo.spec\ndry_run: true\ndry-run: would delete file foo.spec from package K in project P\n[dry-run] would: delete file P/K/foo.spec"
        );
        let (payload, text) = delete_file_result("P", "K", "foo.spec", false, None);
        assert_eq!(payload["dry_run"], false);
        assert_eq!(
            text,
            "project: P package: K file: foo.spec\ndry_run: false\ndeleted file foo.spec from package K in project P"
        );
    }

    #[test]
    fn set_project_meta_parses_field_flags() {
        let parsed = parse(&[
            "geectl",
            "remote",
            "set-project-meta",
            "home:alice",
            "--title",
            "Alice",
            "--url",
            "https://example.org",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::SetProjectMeta {
                project,
                title: Some(title),
                description: None,
                url: Some(url),
                scmsync: None,
                devel_project: None,
                add_person,
                remove_person,
                from_file: None,
            } if project == "home:alice"
                && title == "Alice"
                && url == "https://example.org"
                && add_person.is_empty()
                && remove_person.is_empty()
        ));
    }

    #[test]
    fn set_project_meta_parses_from_file() {
        let parsed = parse(&[
            "geectl",
            "remote",
            "set-project-meta",
            "home:alice",
            "--from-file",
            "meta.xml",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::SetProjectMeta {
                project,
                from_file: Some(path),
                title: None,
                ..
            } if project == "home:alice" && path.as_path() == Path::new("meta.xml")
        ));
    }

    #[test]
    fn set_project_meta_from_file_conflicts_with_field_flags() {
        // The leaves are bimodal: `--from-file` and the field
        // options are mutually exclusive, so clap refuses the pair
        // as a usage error.
        let err = Cli::try_parse_from([
            "geectl",
            "remote",
            "set-project-meta",
            "home:alice",
            "--from-file",
            "meta.xml",
            "--title",
            "Alice",
        ])
        .unwrap_err();
        assert_eq!(err.exit_code(), 2);
    }

    #[test]
    fn set_project_meta_from_file_conflicts_with_person_flags() {
        let err = Cli::try_parse_from([
            "geectl",
            "remote",
            "set-project-meta",
            "home:alice",
            "--from-file",
            "meta.xml",
            "--add-person",
            "alice:maintainer",
        ])
        .unwrap_err();
        assert_eq!(err.exit_code(), 2);
    }

    #[test]
    fn set_package_meta_parses_field_flags() {
        let parsed = parse(&[
            "geectl",
            "remote",
            "set-package-meta",
            "P",
            "K",
            "--releasename",
            "vim",
            "--devel-project",
            "devel:languages:vim",
            "--force",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::SetPackageMeta {
                project,
                package,
                releasename: Some(releasename),
                devel_project: Some(devel),
                force: true,
                ..
            } if project == "P" && package == "K" && releasename == "vim" && devel == "devel:languages:vim"
        ));
    }

    #[test]
    fn set_package_meta_parses_from_file() {
        let parsed = parse(&[
            "geectl",
            "remote",
            "set-package-meta",
            "P",
            "K",
            "--from-file",
            "meta.xml",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::SetPackageMeta {
                project,
                package,
                from_file: Some(path),
                title: None,
                ..
            } if project == "P" && package == "K" && path.as_path() == Path::new("meta.xml")
        ));
    }

    #[test]
    fn set_package_meta_from_file_conflicts_with_field_flags() {
        // The leaves are bimodal: `--from-file` and the field
        // options are mutually exclusive, so clap refuses the pair
        // as a usage error.
        let err = Cli::try_parse_from([
            "geectl",
            "remote",
            "set-package-meta",
            "P",
            "K",
            "--from-file",
            "meta.xml",
            "--devel-package",
            "vim",
        ])
        .unwrap_err();
        assert_eq!(err.exit_code(), 2);
    }

    /// Helper run only as a subprocess by `set_package_meta_person_changes_refuse_a_devel_project_target_when_the_guard_is_on`: the guard
    /// reads its opt-in from the process environment, which cannot
    /// be set in-process without changing what other tests in the
    /// shared process read. Run directly it does nothing.
    #[test]
    fn set_package_meta_person_changes_refuse_a_devel_project_target_when_the_guard_is_on_subprocess_helper(
    ) {
        if std::env::var("GEectl_GUARD_SUBPROCESS").as_deref() != Ok("1") {
            return;
        }
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/public/source/openSUSE:Factory/foo/_meta",
            "<package name=\"foo\" project=\"openSUSE:Factory\"><devel project=\"devel:tools\" package=\"foo\"/></package>",
        );
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let flags = PackageMetaFlags {
            title: None,
            description: None,
            url: None,
            scmsync: None,
            releasename: None,
            devel_project: None,
            devel_package: None,
            add_person: vec![RoleGrant::person("bob", "maintainer")],
            remove_person: vec!["alice".to_string()],
        };
        let removals = vec![("alice".to_string(), vec!["maintainer".to_string()])];
        let err = apply_package_person_changes(
            &client,
            "devel:tools",
            "foo",
            &removals,
            &flags,
            &DryRun::new(false),
            DevelGuardBypass::Enforce,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::DevelProjectWrite);
        // The guard's Factory lookup is the only request: the
        // refusal runs before any person change, so nothing is
        // read or written past it.
        assert_eq!(
            http.get_calls(),
            vec![(
                "https://api.opensuse.org/public/source/openSUSE:Factory/foo/_meta".to_string(),
                false
            )]
        );
        assert!(http.put_calls().is_empty());
    }
    #[test]
    fn set_package_meta_person_changes_refuse_a_devel_project_target_when_the_guard_is_on() {
        run_test_in_subprocess(
            "cli_remote::tests::set_package_meta_person_changes_refuse_a_devel_project_target_when_the_guard_is_on_subprocess_helper",
            &[
                ("GEECTL_GUARD_DEVEL_WRITES", "1"),
                ("GEectl_GUARD_SUBPROCESS", "1"),
            ],
        );
    }

    /// Helper run only as a subprocess by `set_package_meta_person_changes_force_bypasses_the_devel_project_guard`: the guard
    /// reads its opt-in from the process environment, which cannot
    /// be set in-process without changing what other tests in the
    /// shared process read. Run directly it does nothing.
    #[test]
    fn set_package_meta_person_changes_force_bypasses_the_devel_project_guard_subprocess_helper() {
        if std::env::var("GEectl_GUARD_SUBPROCESS").as_deref() != Ok("1") {
            return;
        }
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/source/devel:tools/foo/_meta",
                "<package name=\"foo\" project=\"devel:tools\"><title>Old title</title><person userid=\"alice\" role=\"maintainer\"/></package>",
            )
            .with_put(
                "https://api.opensuse.org/source/devel:tools/foo/_meta",
                "<status code=\"ok\" />",
            );
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let flags = PackageMetaFlags {
            title: None,
            description: None,
            url: None,
            scmsync: None,
            releasename: None,
            devel_project: None,
            devel_package: None,
            add_person: vec![RoleGrant::person("bob", "maintainer")],
            remove_person: vec!["alice".to_string()],
        };
        let removals = vec![("alice".to_string(), vec!["maintainer".to_string()])];
        assert!(apply_package_person_changes(
            &client,
            "devel:tools",
            "foo",
            &removals,
            &flags,
            &DryRun::new(false),
            DevelGuardBypass::Bypass,
        )
        .is_ok());
        // One PUT per person change: the removal, then the add.
        assert_eq!(http.put_calls().len(), 2);
    }
    #[test]
    fn set_package_meta_person_changes_force_bypasses_the_devel_project_guard() {
        run_test_in_subprocess(
            "cli_remote::tests::set_package_meta_person_changes_force_bypasses_the_devel_project_guard_subprocess_helper",
            &[
                ("GEECTL_GUARD_DEVEL_WRITES", "1"),
                ("GEectl_GUARD_SUBPROCESS", "1"),
            ],
        );
    }

    #[test]
    fn update_package_meta_from_spec_parses_optional_spec() {
        let parsed = parse(&[
            "geectl",
            "remote",
            "update-package-meta-from-spec",
            "P",
            "K",
            "--spec",
            "vim.spec",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::UpdatePackageMetaFromSpec {
                project,
                package,
                spec: Some(spec),
                force,
            } if project == "P" && package == "K" && spec == "vim.spec" && !force
        ));
        let parsed = parse(&[
            "geectl",
            "remote",
            "update-package-meta-from-spec",
            "P",
            "K",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::UpdatePackageMetaFromSpec { spec: None, .. }
        ));
        let parsed = parse(&[
            "geectl",
            "remote",
            "update-package-meta-from-spec",
            "P",
            "K",
            "--force",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::UpdatePackageMetaFromSpec { force: true, .. }
        ));
    }

    #[test]
    fn merge_project_meta_keeps_unmentioned_fields() {
        let current = sample_project_meta();
        let flags = ProjectMetaFlags {
            title: Some("New title".to_string()),
            description: None,
            url: None,
            scmsync: Some("https://github.com/openSUSE/factory.git".to_string()),
            devel_project: None,
            add_person: vec![],
            remove_person: vec![],
        };
        let merged = merge_project_meta(&current, &flags);
        assert_eq!(merged.title, Some("New title".to_string()));
        assert_eq!(
            merged.description,
            Some("The rolling distribution".to_string())
        );
        assert_eq!(merged.url, Some("https://www.opensuse.org".to_string()));
        assert_eq!(
            merged.scmsync,
            Some("https://github.com/openSUSE/factory.git".to_string())
        );
        assert_eq!(merged.devel, None);
        assert_eq!(merged.persons, current.persons);
        assert_eq!(merged.repositories, current.repositories);
    }

    #[test]
    fn merge_package_meta_defaults_devel_package_to_the_package_name() {
        let current = PackageMeta {
            name: "vim".to_string(),
            project: "P".to_string(),
            title: None,
            description: None,
            url: None,
            scmsync: None,
            releasename: None,
            devel: None,
            persons: vec![],
            groups: vec![],
            build: vec![],
        };
        let flags = PackageMetaFlags {
            title: None,
            description: None,
            url: None,
            scmsync: None,
            releasename: None,
            devel_project: Some("devel:languages:vim".to_string()),
            devel_package: None,
            add_person: vec![],
            remove_person: vec![],
        };
        let merged = merge_package_meta(&current, &flags).unwrap();
        assert_eq!(
            merged.devel,
            Some(("devel:languages:vim".to_string(), "vim".to_string()))
        );
    }

    #[test]
    fn merge_package_meta_devel_package_alone_needs_a_devel_project() {
        let current = PackageMeta {
            name: "vim".to_string(),
            project: "P".to_string(),
            title: None,
            description: None,
            url: None,
            scmsync: None,
            releasename: None,
            devel: None,
            persons: vec![],
            groups: vec![],
            build: vec![],
        };
        let flags = PackageMetaFlags {
            title: None,
            description: None,
            url: None,
            scmsync: None,
            releasename: None,
            devel_project: None,
            devel_package: Some("other".to_string()),
            add_person: vec![],
            remove_person: vec![],
        };
        // Both modes reject the pair: live reads the current meta and
        // finds no devel project; dry-run never reads the current meta,
        // so the pair is an error there too.
        let err = merge_package_meta(&current, &flags).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        // With a devel project already set on the package, the pair
        // resolves against it.
        let current = PackageMeta {
            devel: Some(("devel:languages:vim".to_string(), "vim".to_string())),
            ..current
        };
        let merged = merge_package_meta(&current, &flags).unwrap();
        assert_eq!(
            merged.devel,
            Some(("devel:languages:vim".to_string(), "other".to_string()))
        );
    }

    #[test]
    fn meta_fields_rejects_an_empty_flag_set() {
        let project_flags = ProjectMetaFlags {
            title: None,
            description: None,
            url: None,
            scmsync: None,
            devel_project: None,
            add_person: vec![],
            remove_person: vec![],
        };
        assert!(project_meta_fields(&project_flags).is_err());
        let package_flags = PackageMetaFlags {
            title: None,
            description: None,
            url: None,
            scmsync: None,
            releasename: None,
            devel_project: None,
            devel_package: None,
            add_person: vec![],
            remove_person: vec![],
        };
        assert!(package_meta_fields(&package_flags).is_err());
    }

    #[test]
    fn parse_person_roles_splits_login_and_role() {
        let grants =
            parse_person_roles(&["alice:maintainer".to_string(), "bob:reviewer".to_string()])
                .unwrap();
        assert_eq!(grants.len(), 2);
        assert_eq!(grants[0].person.as_deref(), Some("alice"));
        assert_eq!(grants[0].role, "maintainer");
        assert_eq!(grants[1].person.as_deref(), Some("bob"));
        assert_eq!(grants[1].role, "reviewer");
        assert!(parse_person_roles(&["alice".to_string()]).is_err());
        assert!(parse_person_roles(&[":maintainer".to_string()]).is_err());
        assert!(parse_person_roles(&["alice:".to_string()]).is_err());
        assert!(parse_person_roles(&["".to_string()]).is_err());
    }

    #[test]
    fn validate_person_logins_rejects_an_invalid_login() {
        assert!(validate_person_logins(&["alice".to_string()]).is_ok());
        assert!(validate_person_logins(&["".to_string()]).is_err());
        assert!(validate_person_logins(&["bad login".to_string()]).is_err());
        assert!(validate_person_logins(&["a/b".to_string()]).is_err());
        assert!(validate_person_logins(&["a:b".to_string()]).is_err());
    }

    #[test]
    fn meta_fields_lists_person_changes() {
        let flags = ProjectMetaFlags {
            title: None,
            description: None,
            url: None,
            scmsync: None,
            devel_project: None,
            add_person: vec![RoleGrant::person("alice", "maintainer")],
            remove_person: vec!["bob".to_string()],
        };
        assert_eq!(
            project_meta_fields(&flags).unwrap(),
            vec![
                "add-person: alice:maintainer".to_string(),
                "remove-person: bob".to_string(),
            ]
        );
        let flags = PackageMetaFlags {
            title: None,
            description: None,
            url: None,
            scmsync: None,
            releasename: None,
            devel_project: None,
            devel_package: None,
            add_person: vec![RoleGrant::person("alice", "bugowner")],
            remove_person: vec![],
        };
        assert_eq!(
            package_meta_fields(&flags).unwrap(),
            vec!["add-person: alice:bugowner".to_string()]
        );
    }

    #[test]
    fn roles_of_person_deduplicates_in_meta_order() {
        let persons = vec![
            NamedRole {
                name: "alice".to_string(),
                role: "maintainer".to_string(),
                email: None,
                realname: None,
            },
            NamedRole {
                name: "bob".to_string(),
                role: "reviewer".to_string(),
                email: None,
                realname: None,
            },
            NamedRole {
                name: "alice".to_string(),
                role: "reviewer".to_string(),
                email: None,
                realname: None,
            },
            NamedRole {
                name: "alice".to_string(),
                role: "maintainer".to_string(),
                email: None,
                realname: None,
            },
        ];
        assert_eq!(
            roles_of_person(&persons, "alice"),
            vec!["maintainer", "reviewer"]
        );
        assert!(roles_of_person(&persons, "carol").is_empty());
    }

    #[test]
    fn validate_person_roles_rejects_an_unknown_role() {
        assert!(
            validate_person_roles(&[RoleGrant::person("alice", "maintainer")], "project P").is_ok()
        );
        let err =
            validate_person_roles(&[RoleGrant::person("alice", "admin")], "project P").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert_eq!(
            err.context,
            "invalid OBS role \"admin\" for project P; roles are maintainer, bugowner, reviewer, downloader, reader"
        );
    }

    #[test]
    fn plan_project_removals_refuses_the_last_maintainer_and_an_unknown_login() {
        let mut meta = sample_project_meta();
        // alice is the only maintainer: removing her is refused.
        assert!(
            plan_project_removals("openSUSE:Factory", &meta, &["alice".to_string()], &[]).is_err()
        );
        // bob holds no role: an error, never a silent no-op.
        assert!(
            plan_project_removals("openSUSE:Factory", &meta, &["bob".to_string()], &[]).is_err()
        );
        // With a second maintainer, removing alice plans her roles.
        meta.persons.push(NamedRole {
            name: "bob".to_string(),
            role: "maintainer".to_string(),
            email: None,
            realname: None,
        });
        assert_eq!(
            plan_project_removals("openSUSE:Factory", &meta, &["alice".to_string()], &[]).unwrap(),
            vec![("alice".to_string(), vec!["maintainer".to_string()])]
        );
    }

    #[test]
    fn plan_package_removals_allows_the_last_maintainer() {
        let meta = PackageMeta {
            name: "vim".to_string(),
            project: "P".to_string(),
            title: None,
            description: None,
            url: None,
            scmsync: None,
            releasename: None,
            devel: None,
            persons: vec![NamedRole {
                name: "alice".to_string(),
                role: "maintainer".to_string(),
                email: None,
                realname: None,
            }],
            groups: vec![],
            build: vec![],
        };
        assert_eq!(
            plan_package_removals("P", "vim", &meta, &["alice".to_string()]).unwrap(),
            vec![("alice".to_string(), vec!["maintainer".to_string()])]
        );
        assert!(plan_package_removals("P", "vim", &meta, &["bob".to_string()]).is_err());
    }

    #[test]
    fn parse_person_roles_rejects_an_invalid_login_and_dedupes_repeats() {
        assert!(parse_person_roles(&["a/b:maintainer".to_string()]).is_err());
        let grants = parse_person_roles(&[
            "alice:maintainer".to_string(),
            "alice:maintainer".to_string(),
            "alice:reviewer".to_string(),
        ])
        .unwrap();
        assert_eq!(grants.len(), 2);
        assert_eq!(grants[0].role, "maintainer");
        assert_eq!(grants[1].role, "reviewer");
    }

    #[test]
    fn dedupe_logins_keeps_the_first_occurrence() {
        assert_eq!(
            dedupe_logins(vec![
                "bob".to_string(),
                "alice".to_string(),
                "bob".to_string()
            ]),
            vec!["bob".to_string(), "alice".to_string()]
        );
    }

    /// Write `contents` to a fresh temp file and return its path;
    /// the caller removes it. The name carries the process id and
    /// a counter so parallel tests never share a file.
    fn write_temp_meta_file(contents: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "geectl-from-file-test-{}-{n}.xml",
            std::process::id()
        ));
        std::fs::write(&path, contents).unwrap();
        path
    }

    #[test]
    fn read_project_meta_file_parses_the_whole_document() {
        let path = write_temp_meta_file(
            "<project name=\"home:alice\">\
             <title>Alice</title>\
             <description>Home project</description>\
             <url>https://example.org</url>\
             <devel project=\"openSUSE:Factory\"/>\
             <person userid=\"alice\" role=\"maintainer\"/>\
             <repository name=\"standard\">\
             <path project=\"openSUSE:Factory\" repository=\"standard\"/>\
             <arch>x86_64</arch>\
             </repository></project>",
        );
        let meta = read_project_meta_file(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(meta.name, "home:alice");
        assert_eq!(meta.title.as_deref(), Some("Alice"));
        assert_eq!(meta.description.as_deref(), Some("Home project"));
        assert_eq!(meta.url.as_deref(), Some("https://example.org"));
        assert_eq!(meta.devel.as_deref(), Some("openSUSE:Factory"));
        assert_eq!(meta.persons.len(), 1);
        assert_eq!(meta.persons[0].name, "alice");
        assert_eq!(meta.repositories.len(), 1);
        assert_eq!(meta.repositories[0].name, "standard");
        assert_eq!(meta.repositories[0].arch, vec!["x86_64".to_string()]);
    }

    #[test]
    fn read_project_meta_file_missing_file_names_the_path() {
        let path = std::env::temp_dir().join(format!(
            "geectl-from-file-test-no-such-file-{}.xml",
            std::process::id()
        ));
        let err = read_project_meta_file(&path).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.context.contains("cannot read "));
        assert!(err.context.contains(&path.display().to_string()));
    }

    #[test]
    fn read_project_meta_file_malformed_names_the_file() {
        let path = write_temp_meta_file("not a meta document");
        let err = read_project_meta_file(&path).unwrap_err();
        let _ = std::fs::remove_file(&path);
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert_eq!(
            err.context,
            format!(
                "cannot parse meta file {}: not a <project> document",
                path.display()
            )
        );
    }

    #[test]
    fn read_project_meta_file_rejects_a_package_json_document() {
        let path =
            write_temp_meta_file(r#"{"name": "foo", "project": "home:alice", "title": "Foo"}"#);
        let err = read_project_meta_file(&path).unwrap_err();
        let _ = std::fs::remove_file(&path);
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert_eq!(
            err.context,
            format!(
                "cannot parse meta file {}: the file holds package meta, not project meta",
                path.display()
            )
        );
    }

    #[test]
    fn read_project_meta_file_rejects_a_repository_without_a_name() {
        let path = write_temp_meta_file(
            "<project name=\"home:alice\">\
             <repository><arch>x86_64</arch></repository></project>",
        );
        let err = read_project_meta_file(&path).unwrap_err();
        let _ = std::fs::remove_file(&path);
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.context.contains("<repository> without name"));
    }

    #[test]
    fn read_project_meta_file_rejects_an_unterminated_element() {
        // The project-level gate catches the unterminated child
        // before the descendant readers do, so the rejection names
        // the element and its offset; the file error keeps only the
        // detail.

        let path = write_temp_meta_file(
            "<project name=\"home:alice\">\
             <person userid=\"alice\" role=\"maintainer\"></project>",
        );
        let err = read_project_meta_file(&path).unwrap_err();
        let _ = std::fs::remove_file(&path);
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert_eq!(
            err.context,
            format!(
                "cannot parse meta file {}: unterminated <person> in <project> at offset 0",
                path.display()
            )
        );
    }

    #[test]
    fn read_project_meta_file_rejects_a_person_without_a_userid() {
        // The parse skips a role-less element, as for a server
        // response; the file check rejects it and names the file.
        let path = write_temp_meta_file(
            "<project name=\"home:alice\">\
             <person role=\"maintainer\"/></project>",
        );
        let err = read_project_meta_file(&path).unwrap_err();
        let _ = std::fs::remove_file(&path);
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert_eq!(
            err.context,
            format!(
                "cannot parse meta file {}: <person> without userid",
                path.display()
            )
        );
    }

    #[test]
    fn read_project_meta_file_rejects_a_person_without_a_role() {
        let path = write_temp_meta_file(
            "<project name=\"home:alice\">\
             <person userid=\"alice\"/></project>",
        );
        let err = read_project_meta_file(&path).unwrap_err();
        let _ = std::fs::remove_file(&path);
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert_eq!(
            err.context,
            format!(
                "cannot parse meta file {}: <person> without role",
                path.display()
            )
        );
    }

    #[test]
    fn read_project_meta_file_rejects_an_unknown_role() {
        let path = write_temp_meta_file(
            "<project name=\"home:alice\">\
             <person userid=\"alice\" role=\"wizard\"/></project>",
        );
        let err = read_project_meta_file(&path).unwrap_err();
        let _ = std::fs::remove_file(&path);
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert_eq!(
            err.context,
            format!(
                "cannot parse meta file {}: invalid OBS role \"wizard\" for person \"alice\"; roles are maintainer, bugowner, reviewer, downloader, reader",
                path.display()
            )
        );
    }

    #[test]
    fn read_project_meta_file_rejects_a_group_without_a_groupid() {
        let path = write_temp_meta_file(
            "<project name=\"home:alice\">\
             <group role=\"maintainer\"/></project>",
        );
        let err = read_project_meta_file(&path).unwrap_err();
        let _ = std::fs::remove_file(&path);
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert_eq!(
            err.context,
            format!(
                "cannot parse meta file {}: <group> without groupid",
                path.display()
            )
        );
    }

    #[test]
    fn read_package_meta_file_parses_the_whole_document() {
        let path = write_temp_meta_file(
            "<package name=\"vim\" project=\"home:alice\">\
             <title>Vim</title>\
             <url>https://example.org/vim</url>\
             <releasename>vim</releasename>\
             <devel project=\"devel:languages:vim\" package=\"vim\"/>\
             <person userid=\"alice\" role=\"maintainer\"/>\
             </package>",
        );
        let meta = read_package_meta_file(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(meta.name, "vim");
        assert_eq!(meta.project, "home:alice");
        assert_eq!(meta.title.as_deref(), Some("Vim"));
        assert_eq!(meta.releasename.as_deref(), Some("vim"));
        assert_eq!(
            meta.devel,
            Some(("devel:languages:vim".to_string(), "vim".to_string()))
        );
        assert_eq!(meta.persons.len(), 1);
    }

    #[test]
    fn read_package_meta_file_rejects_a_project_document() {
        let path = write_temp_meta_file("<project name=\"home:alice\"></project>");
        let err = read_package_meta_file(&path).unwrap_err();
        let _ = std::fs::remove_file(&path);
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert_eq!(
            err.context,
            format!(
                "cannot parse meta file {}: not a <package> document",
                path.display()
            )
        );
    }

    #[test]
    fn read_project_meta_file_rejects_a_package_document() {
        let path = write_temp_meta_file("<package name=\"vim\" project=\"home:alice\"></package>");
        let err = read_project_meta_file(&path).unwrap_err();
        let _ = std::fs::remove_file(&path);
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert_eq!(
            err.context,
            format!(
                "cannot parse meta file {}: not a <project> document",
                path.display()
            )
        );
    }

    #[test]
    fn read_package_meta_file_rejects_a_person_without_a_role() {
        // The file check runs on the package reader too.
        let path = write_temp_meta_file(
            "<package name=\"vim\" project=\"home:alice\">\
             <person userid=\"alice\"/></package>",
        );
        let err = read_package_meta_file(&path).unwrap_err();
        let _ = std::fs::remove_file(&path);
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert_eq!(
            err.context,
            format!(
                "cannot parse meta file {}: <person> without role",
                path.display()
            )
        );
    }

    #[test]
    fn package_meta_read_uses_the_authenticated_route_with_credentials() {
        // With credentials configured the read takes the authenticated
        // route, never the public one: the public route keeps answering
        // 404 for a package created after an earlier read of the same
        // name, while the authenticated route sees it at once. The
        // authenticated body also carries the `<scmsync>` the public
        // route omits.
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/source/openSUSE:Factory/foo/_meta",
            "<package name=\"foo\" project=\"openSUSE:Factory\"><title>Foo</title><scmsync>https://example.org/foo#main</scmsync></package>",
        );
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let meta = package_meta_for_read(&client, "openSUSE:Factory", "foo").unwrap();
        assert_eq!(meta.name, "foo");
        assert_eq!(meta.project, "openSUSE:Factory");
        assert_eq!(
            meta.scmsync.as_deref(),
            Some("https://example.org/foo#main")
        );
        assert!(http.get_calls().contains(&(
            "https://api.opensuse.org/source/openSUSE:Factory/foo/_meta".to_string(),
            true
        )));
        assert!(
            !http.get_calls().iter().any(|(url, _)| url
                == "https://api.opensuse.org/public/source/openSUSE:Factory/foo/_meta"),
            "the credentialed package-meta read must not use the public route: {:?}",
            http.get_calls()
        );
    }

    #[test]
    fn package_meta_read_uses_the_public_route_without_credentials() {
        // Without credentials the read stays on the public route: the
        // credential-free read of a public package keeps working.
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/public/source/openSUSE:Factory/foo/_meta",
            "<package name=\"foo\" project=\"openSUSE:Factory\"><title>Foo</title></package>",
        );
        let client = ObsClient::new(&http);
        let meta = package_meta_for_read(&client, "openSUSE:Factory", "foo").unwrap();
        assert_eq!(meta.name, "foo");
        assert_eq!(meta.project, "openSUSE:Factory");
        assert!(http.get_calls().contains(&(
            "https://api.opensuse.org/public/source/openSUSE:Factory/foo/_meta".to_string(),
            false
        )));
        assert!(
            !http
                .get_calls()
                .iter()
                .any(|(url, _)| url == "https://api.opensuse.org/source/openSUSE:Factory/foo/_meta"),
            "the credential-free package-meta read must not use the authenticated route: {:?}",
            http.get_calls()
        );
    }

    #[test]
    fn project_meta_read_uses_the_authenticated_route_with_credentials() {
        // With credentials configured the read takes the authenticated
        // route, never the public one: the public route keeps answering
        // 404 for a project created after an earlier read of the same
        // name, and answers 404 for a hidden (access-disabled) project
        // even though it exists. The authenticated body also carries
        // the `<scmsync>` the public route omits.
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/source/home:alice/_meta",
            "<project name=\"home:alice\"><title>Home</title><scmsync>https://example.org/alice#main</scmsync></project>",
        );
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let meta = project_meta_for_read(&client, "home:alice").unwrap();
        assert_eq!(meta.name, "home:alice");
        assert_eq!(meta.title.as_deref(), Some("Home"));
        assert_eq!(
            meta.scmsync.as_deref(),
            Some("https://example.org/alice#main")
        );
        assert!(http.get_calls().contains(&(
            "https://api.opensuse.org/source/home:alice/_meta".to_string(),
            true
        )));
        assert!(
            !http
                .get_calls()
                .iter()
                .any(|(url, _)| url == "https://api.opensuse.org/public/source/home:alice/_meta"),
            "the credentialed project-meta read must not use the public route: {:?}",
            http.get_calls()
        );
    }

    #[test]
    fn project_meta_read_uses_the_public_route_without_credentials() {
        // Without credentials the read stays on the public route: the
        // credential-free read of a public project keeps working.
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/public/source/home:alice/_meta",
            "<project name=\"home:alice\"><title>Home</title></project>",
        );
        let client = ObsClient::new(&http);
        let meta = project_meta_for_read(&client, "home:alice").unwrap();
        assert_eq!(meta.name, "home:alice");
        assert_eq!(meta.title.as_deref(), Some("Home"));
        assert!(http.get_calls().contains(&(
            "https://api.opensuse.org/public/source/home:alice/_meta".to_string(),
            false
        )));
        assert!(
            !http
                .get_calls()
                .iter()
                .any(|(url, _)| url == "https://api.opensuse.org/source/home:alice/_meta"),
            "the credential-free project-meta read must not use the authenticated route: {:?}",
            http.get_calls()
        );
    }

    #[test]
    fn credential_requiring_commands_are_the_live_mutations_and_the_authenticated_reads() {
        // The systemic rule: only a command that requires credentials
        // fails the call on absent credentials. A live mutation writes
        // to OBS; the listed reads need credentials — a token listing
        // reads the caller's own tokens, list-projects and
        // package-log have no public route, the flagged list-files
        // and project-diff variants read authenticated routes,
        // maintainers-union needs OBS credentials for the owners
        // read, and the search, owners, whois, group, staging and
        // scmsync-search reads refuse in the library before any
        // request. Every other read — public or dual-route —
        // completes without them.
        let project_meta = parse(&["geectl", "remote", "project-meta", "home:alice"]);
        let package_meta = parse(&["geectl", "remote", "package-meta", "P", "K"]);
        let package_scmsync = parse(&["geectl", "remote", "package-scmsync", "P", "K"]);
        let cat = parse(&["geectl", "remote", "cat", "P", "K", "f"]);
        let list_files = parse(&["geectl", "remote", "list-files", "P", "K"]);
        let project_diff = parse(&["geectl", "remote", "project-diff", "P", "Q"]);
        let list_tokens = parse(&["geectl", "remote", "list-tokens"]);
        let list_projects = parse(&["geectl", "remote", "list-projects"]);
        let package_log = parse(&["geectl", "remote", "package-log", "P", "K"]);
        let search_packages = parse(&["geectl", "remote", "search-packages", "vim"]);
        let search_projects = parse(&["geectl", "remote", "search-projects", "vim"]);
        let search_packages_by_person =
            parse(&["geectl", "remote", "search-packages-by-person", "alice"]);
        let search_projects_by_person =
            parse(&["geectl", "remote", "search-projects-by-person", "alice"]);
        let devel_packages = parse(&["geectl", "remote", "devel-packages", "P"]);
        let owners = parse(&["geectl", "remote", "owners", "P", "K"]);
        let owners_for_binary = parse(&["geectl", "remote", "owners-for-binary", "foo"]);
        let owners_for_package = parse(&["geectl", "remote", "owners-for-package", "foo"]);
        let maintainers = parse(&["geectl", "remote", "maintainers", "P", "K"]);
        let whois = parse(&["geectl", "remote", "whois", "alice"]);
        let group_members = parse(&["geectl", "remote", "group-members", "factory"]);
        let list_staging_projects = parse(&["geectl", "remote", "list-staging-projects", "P"]);
        let staging_project = parse(&["geectl", "remote", "staging-project", "P", "A"]);
        let count_scmsync_projects = parse(&[
            "geectl",
            "remote",
            "count-scmsync-projects",
            "https://example.org/",
        ]);
        let list_scmsync_projects = parse(&[
            "geectl",
            "remote",
            "list-scmsync-projects",
            "https://example.org/",
        ]);
        let list_files_deleted = parse(&[
            "geectl",
            "remote",
            "list-files",
            "P",
            "K",
            "--include-deleted",
        ]);
        let project_diff_annotated = parse(&[
            "geectl",
            "remote",
            "project-diff",
            "P",
            "Q",
            "--annotate-requests",
        ]);
        let maintainers_union = parse(&["geectl", "remote", "maintainers-union", "P", "K"]);
        // Every mutation, not just one of them: no credentials in
        // dry-run, credentials required when live. The enumeration
        // must stay in sync with `remote_is_mutation` — a mutation
        // missing here is unpinned, and one missing there is
        // unclassified.
        let mutations = [
            parse(&[
                "geectl", "remote", "repo-add", "P", "R", "--arch", "x86_64", "--path", "P/R",
            ]),
            parse(&["geectl", "remote", "repo-remove", "P", "R"]),
            parse(&["geectl", "remote", "repo-disable", "P", "K", "R"]),
            parse(&["geectl", "remote", "repo-enable", "P", "K", "R"]),
            parse(&[
                "geectl",
                "remote",
                "upload-file",
                "P",
                "K",
                "f",
                "--from",
                "/tmp/x",
            ]),
            parse(&[
                "geectl",
                "remote",
                "create-project",
                "P",
                "--title",
                "T",
                "--description",
                "D",
            ]),
            parse(&[
                "geectl",
                "remote",
                "create-package",
                "P",
                "K",
                "--title",
                "T",
                "--description",
                "D",
            ]),
            parse(&[
                "geectl",
                "remote",
                "create-token",
                "--operation",
                "runservice",
            ]),
            parse(&["geectl", "remote", "delete-token", "123"]),
            parse(&["geectl", "remote", "set-project-meta", "P"]),
            parse(&["geectl", "remote", "set-package-meta", "P", "K"]),
            parse(&[
                "geectl",
                "remote",
                "update-package-meta-from-spec",
                "P",
                "K",
            ]),
            parse(&["geectl", "remote", "convert-to-gitea", "P", "K"]),
            parse(&["geectl", "remote", "delete-package", "P", "K"]),
            parse(&["geectl", "remote", "delete-link", "P", "K"]),
            parse(&["geectl", "remote", "delete-file", "P", "K", "f"]),
            parse(&["geectl", "remote", "delete-project", "P"]),
            parse(&["geectl", "remote", "undelete-package", "P", "K"]),
            parse(&["geectl", "remote", "undelete-project", "P"]),
            parse(&[
                "geectl",
                "remote",
                "aggregate-package",
                "SP",
                "SK",
                "TP",
                "TK",
            ]),
            parse(&["geectl", "remote", "release-package", "P", "K"]),
            parse(&["geectl", "remote", "release-project", "P"]),
            parse(&["geectl", "remote", "lock", "P"]),
            parse(&["geectl", "remote", "unlock", "P", "--comment", "C"]),
            parse(&["geectl", "remote", "add-channels", "P"]),
            parse(&["geectl", "remote", "add-containers", "P", "K"]),
        ];
        assert_eq!(
            mutations.len(),
            26,
            "the mutations list must cover every variant `remote_is_mutation` enumerates"
        );
        for command in [
            &project_meta,
            &package_meta,
            &package_scmsync,
            &cat,
            &list_files,
            &project_diff,
        ] {
            assert!(
                !remote_requires_credentials(command, false),
                "{command:?} must not require credentials"
            );
            assert!(
                !remote_requires_credentials(command, true),
                "{command:?} must not require credentials when live"
            );
        }
        for command in [
            &list_tokens,
            &list_projects,
            &package_log,
            &list_files_deleted,
            &project_diff_annotated,
            &maintainers_union,
            &search_packages,
            &search_projects,
            &search_packages_by_person,
            &search_projects_by_person,
            &devel_packages,
            &owners,
            &owners_for_binary,
            &owners_for_package,
            &maintainers,
            &whois,
            &group_members,
            &list_staging_projects,
            &staging_project,
            &count_scmsync_projects,
            &list_scmsync_projects,
        ] {
            assert!(
                remote_requires_credentials(command, false),
                "{command:?} must require credentials"
            );
            assert!(
                remote_requires_credentials(command, true),
                "{command:?} must require credentials when live"
            );
        }
        for command in &mutations {
            assert!(
                remote_is_mutation(command),
                "{command:?} must be classified as a mutation"
            );
            assert!(
                !remote_requires_credentials(command, false),
                "{command:?} must not require credentials in dry-run"
            );
            assert!(
                remote_requires_credentials(command, true),
                "{command:?} must require credentials when live"
            );
        }
    }

    #[test]
    fn credential_resolve_skips_only_when_nothing_is_set_anywhere() {
        // The systemic rule in `run_remote`: with `--instance` and
        // nothing set anywhere, a command that does not require
        // credentials never fails the call on absent credentials —
        // the read proceeds publicly instead. Anything set anywhere
        // keeps the strict resolve, and a command that requires
        // credentials never skips it.
        let _lock = OBS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _plain_user = RestoreVar::remove("GEECTL_OBS_USERNAME");
        let _plain_pass = RestoreVar::remove("GEECTL_OBS_PASSWORD");
        let _plain_pass_file = RestoreVar::remove("GEECTL_OBS_PASSWORD_FILE");
        let _plain_key = RestoreVar::remove("GEECTL_OBS_APIKEY");
        let _plain_key_file = RestoreVar::remove("GEECTL_OBS_APIKEY_FILE");
        let _example_user = RestoreVar::remove("GEECTL_OBS_USERNAME_EXAMPLE");
        let _example_pass = RestoreVar::remove("GEECTL_OBS_PASSWORD_EXAMPLE");
        let _example_pass_file = RestoreVar::remove("GEECTL_OBS_PASSWORD_FILE_EXAMPLE");
        let _example_key = RestoreVar::remove("GEECTL_OBS_APIKEY_EXAMPLE");
        let _example_key_file = RestoreVar::remove("GEECTL_OBS_APIKEY_FILE_EXAMPLE");
        let instances = vec![("example".to_string(), "https://api.example.org".to_string())];
        let project_meta = parse(&["geectl", "remote", "project-meta", "home:alice"]);
        let package_meta = parse(&["geectl", "remote", "package-meta", "P", "K"]);
        let search_packages = parse(&["geectl", "remote", "search-packages", "vim"]);
        let set_project_meta = parse(&["geectl", "remote", "set-project-meta", "P"]);
        let list_tokens = parse(&["geectl", "remote", "list-tokens"]);
        let list_projects = parse(&["geectl", "remote", "list-projects"]);
        let package_log = parse(&["geectl", "remote", "package-log", "P", "K"]);
        assert!(remote_skip_credential_resolve(&project_meta, false, &instances).unwrap());
        assert!(remote_skip_credential_resolve(&package_meta, false, &instances).unwrap());
        assert!(!remote_skip_credential_resolve(&search_packages, false, &instances).unwrap());
        assert!(!remote_skip_credential_resolve(&set_project_meta, true, &instances).unwrap());
        assert!(remote_skip_credential_resolve(&set_project_meta, false, &instances).unwrap());
        assert!(!remote_skip_credential_resolve(&list_tokens, false, &instances).unwrap());
        assert!(!remote_skip_credential_resolve(&list_projects, false, &instances).unwrap());
        assert!(!remote_skip_credential_resolve(&package_log, false, &instances).unwrap());
        // Anything set anywhere keeps the strict resolve.
        let _plain_user = RestoreVar::set("GEECTL_OBS_USERNAME", "alice");
        assert!(!remote_skip_credential_resolve(&project_meta, false, &instances).unwrap());
        assert!(!remote_skip_credential_resolve(&search_packages, false, &instances).unwrap());
    }

    #[test]
    fn every_public_read_proceeds_without_credentials() {
        // One loop over every public read: each case parses the CLI
        // command, asserts the strict resolve is skipped with
        // `--instance` and nothing set anywhere, AND executes the
        // read against FakeHttp with a credential-free client,
        // asserting it succeeds — so a public read that cannot run
        // publicly fails here, not just at the resolve. A future
        // public read belongs in this loop; if the mechanism does
        // not cover it, the loop catches it. Reads that require
        // credentials are NOT here — the search, owners, whois,
        // group, staging and scmsync-search reads, plus
        // list-projects, package-log, list-tokens, the live
        // mutations, and the credential-dependent variants — see
        // `credential_requiring_commands_are_the_live_mutations_and_the_authenticated_reads`.
        let _lock = OBS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _plain_user = RestoreVar::remove("GEECTL_OBS_USERNAME");
        let _plain_pass = RestoreVar::remove("GEECTL_OBS_PASSWORD");
        let _plain_pass_file = RestoreVar::remove("GEECTL_OBS_PASSWORD_FILE");
        let _plain_key = RestoreVar::remove("GEECTL_OBS_APIKEY");
        let _plain_key_file = RestoreVar::remove("GEECTL_OBS_APIKEY_FILE");
        let _example_user = RestoreVar::remove("GEECTL_OBS_USERNAME_EXAMPLE");
        let _example_pass = RestoreVar::remove("GEECTL_OBS_PASSWORD_EXAMPLE");
        let _example_pass_file = RestoreVar::remove("GEECTL_OBS_PASSWORD_FILE_EXAMPLE");
        let _example_key = RestoreVar::remove("GEECTL_OBS_APIKEY_EXAMPLE");
        let _example_key_file = RestoreVar::remove("GEECTL_OBS_APIKEY_FILE_EXAMPLE");
        let instances = vec![("example".to_string(), "https://api.example.org".to_string())];
        let dir = TestTempDir::new("public-reads");
        let download_dest = dir.0.join("foo.spec");
        let download_dest_str = download_dest.to_str().unwrap().to_string();
        let directory = "<directory name=\"K\" rev=\"3\" vrev=\"1\" srcmd5=\"0123456789abcdef0123456789abcdef\"><entry name=\"foo.spec\" md5=\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\" size=\"1234\" mtime=\"1700000000\"/><entry name=\"foo.changes\" md5=\"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\" size=\"567\" mtime=\"1700000001\"/><entry name=\"_link\"/><linkinfo project=\"home:Admin\" package=\"K\"/><devel project=\"devel:languages:python\" package=\"K\"/></directory>";
        let plain_directory = "<directory name=\"L\" rev=\"3\" vrev=\"1\" srcmd5=\"0123456789abcdef0123456789abcdef\"><entry name=\"foo.spec\" md5=\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\" size=\"1234\" mtime=\"1700000000\"/><entry name=\"foo.changes\" md5=\"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\" size=\"567\" mtime=\"1700000001\"/></directory>";
        let project_meta = "<project name=\"P\"><title>P project</title><description>The P project</description><url>https://example.com</url><person userid=\"Admin\" role=\"maintainer\"/><repository name=\"standard\"><arch>x86_64</arch></repository></project>";
        let package_meta = "<package name=\"K\" project=\"P\"><title>K package</title><description>A test package</description><url>https://example.com/K</url><releasename>K</releasename><devel project=\"devel:languages:python\" package=\"K\"/><person userid=\"Admin\" role=\"maintainer\"/></package>";
        let devel_meta = "<package name=\"vim\" project=\"openSUSE:Factory\"><devel project=\"devel:languages:python\" package=\"python-vim\"/></package>";
        let obsinfo = "mtime: 1774534342\ncommit: abcdef1234567890abcdef1234567890abcdef12\nurl: https://example.org/K\nrevision: main\n";
        let mut http = FakeHttp::new()
            .with_get("https://api.opensuse.org/public/source/P/K/foo.spec", "Name: foo\nVersion: 1.0\n")
            .with_get_to_file("https://api.opensuse.org/public/source/P/K/foo.spec", b"Name: foo\nVersion: 1.0\n")
            .with_get("https://api.opensuse.org/public/source/P/K", directory)
            .with_get("https://api.opensuse.org/public/source/P/L", plain_directory)
            .with_get(
                "https://api.opensuse.org/public/source/P",
                "<directory><entry name=\"K\"/><entry name=\"L\"/></directory>",
            )
            .with_get(
                "https://api.opensuse.org/public/source/openSUSE:Factory/vim/_meta",
                devel_meta,
            )
            .with_get(
                "https://api.opensuse.org/public/source/P/K?rev=6",
                "<directory><entry name=\"foo.spec\" md5=\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"/><entry name=\"old.txt\" md5=\"oooooooooooooooooooooooooooooooo\"/></directory>",
            )
            .with_get(
                "https://api.opensuse.org/public/source/P/K?rev=7",
                "<directory><entry name=\"foo.spec\" md5=\"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\"/><entry name=\"new.txt\" md5=\"nnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnn\"/></directory>",
            )
            .with_get(
                "https://api.opensuse.org/public/source/P/K/foo.spec?rev=6",
                "Name: K\nVersion: 1.0\n",
            )
            .with_get(
                "https://api.opensuse.org/public/source/P/K/foo.spec?rev=7",
                "Name: K\nVersion: 1.1\n",
            )
            .with_get(
                "https://api.opensuse.org/public/source/P/K/new.txt?rev=7",
                "fresh\n",
            )
            .with_get(
                "https://api.opensuse.org/public/source/P/K/old.txt?rev=6",
                "stale\n",
            )
            .with_get(
                "https://api.opensuse.org/public/source/old/old-pkg",
                "<directory><entry name=\"foo.spec\" md5=\"aaa\"/></directory>",
            )
            .with_get(
                "https://api.opensuse.org/public/source/new/new-pkg",
                "<directory><entry name=\"foo.spec\" md5=\"bbb\"/><entry name=\"extra.txt\" md5=\"eee\"/></directory>",
            )
            .with_get(
                "https://api.opensuse.org/public/source/old/old-pkg/foo.spec",
                "Version: 1.0\n",
            )
            .with_get(
                "https://api.opensuse.org/public/source/new/new-pkg/foo.spec",
                "Version: 1.1\n",
            )
            .with_get(
                "https://api.opensuse.org/public/source/new/new-pkg/extra.txt",
                "extra\n",
            )
            .with_get(
                "https://api.opensuse.org/public/source/old",
                "<directory><entry name=\"K\"/></directory>",
            )
            .with_get(
                "https://api.opensuse.org/public/source/new",
                "<directory><entry name=\"K\"/></directory>",
            )
            .with_get(
                "https://api.opensuse.org/public/source/old/K",
                "<directory><entry name=\"f\" md5=\"aaa\"/></directory>",
            )
            .with_get(
                "https://api.opensuse.org/public/source/new/K",
                "<directory><entry name=\"f\" md5=\"aaa\"/></directory>",
            )
            .with_get("https://api.opensuse.org/public/source/P/_meta", project_meta)
            .with_get("https://api.opensuse.org/public/source/P/K/_meta", package_meta)
            .with_get(
                "https://api.opensuse.org/public/source/P/K/_scmsync.obsinfo",
                obsinfo,
            );
        for (product, version) in [
            ("openSUSE:Factory", "2.0"),
            ("openSUSE:Leap:16.0", "1.9"),
            ("openSUSE:Leap:16.1", "1.9"),
            ("openSUSE:Backports:SLE-16.0", "1.8"),
            ("openSUSE:Backports:SLE-16.1", "1.8"),
            ("openSUSE:Backports:SLE-15-SP7", "1.7"),
            ("openSUSE:Backports:SLE-15-SP7:Update", "1.7"),
            ("SUSE:SLFO:1.2", "1.9"),
            ("SUSE:SLFO:1.3", "1.9"),
        ] {
            http = http.with_get(
                &format!("https://api.opensuse.org/public/source/{product}/vim/vim.spec?expand=1"),
                &format!("Name: vim\nVersion: {version}\nRelease: 1\n"),
            );
        }
        let client = ObsClient::new(&http);
        let download_arg = download_dest_str.as_str();
        let cases: Vec<Vec<&str>> = vec![
            vec!["geectl", "remote", "cat", "P", "K", "foo.spec"],
            vec![
                "geectl",
                "remote",
                "download",
                "P",
                "K",
                "foo.spec",
                "--output",
                download_arg,
            ],
            vec!["geectl", "remote", "list-files", "P", "K"],
            vec!["geectl", "remote", "list-packages", "P"],
            vec!["geectl", "remote", "link-target", "P", "K"],
            vec!["geectl", "remote", "expand-link", "P", "L"],
            vec!["geectl", "remote", "devel-project", "vim"],
            vec!["geectl", "remote", "revision-patch", "P", "K", "7"],
            vec![
                "geectl",
                "remote",
                "diff-packages",
                "old",
                "old-pkg",
                "new",
                "new-pkg",
            ],
            vec!["geectl", "remote", "project-diff", "old", "new"],
            vec!["geectl", "remote", "project-meta", "P"],
            vec!["geectl", "remote", "package-meta", "P", "K"],
            vec!["geectl", "remote", "package-scmsync", "P", "K"],
            vec!["geectl", "remote", "versions", "vim"],
        ];
        for args in &cases {
            let command = parse(args);
            assert!(
                remote_skip_credential_resolve(&command, false, &instances).unwrap(),
                "{args:?} must proceed without credentials"
            );
            // Execute the read with a credential-free client: the
            // call below is the library method the dispatch runs
            // for this command.
            match &command {
                RemoteCommand::Cat {
                    project,
                    package,
                    file,
                    ..
                } => {
                    assert_eq!(
                        client.cat(project, package, file, None).unwrap(),
                        "Name: foo\nVersion: 1.0\n"
                    );
                }
                RemoteCommand::Download {
                    project,
                    package,
                    file,
                    ..
                } => {
                    client
                        .download_source_to_file(project, package, file, None, &download_dest)
                        .unwrap();
                    assert_eq!(
                        std::fs::read_to_string(&download_dest).unwrap(),
                        "Name: foo\nVersion: 1.0\n"
                    );
                }
                RemoteCommand::ListFiles {
                    project, package, ..
                } => {
                    client.list_files(project, package, None, false).unwrap();
                }
                RemoteCommand::ListPackages { project } => {
                    client.list_packages(project).unwrap();
                }
                RemoteCommand::LinkTarget { project, package } => {
                    client.link_target(project, package).unwrap();
                }
                RemoteCommand::ExpandLink {
                    project, package, ..
                } => {
                    client.expand_link(project, package, None).unwrap();
                }
                RemoteCommand::DevelProject {
                    package,
                    target_project,
                } => {
                    let target = target_project.as_deref().unwrap_or("openSUSE:Factory");
                    client.devel_project(target, package).unwrap();
                }
                RemoteCommand::RevisionPatch {
                    project,
                    package,
                    rev,
                } => {
                    client.revision_patch(project, package, *rev).unwrap();
                }
                RemoteCommand::DiffPackages {
                    old_project,
                    old_package,
                    new_project,
                    new_package,
                } => {
                    client
                        .diff_packages(old_project, old_package, new_project, new_package)
                        .unwrap();
                }
                RemoteCommand::ProjectDiff { old, new, .. } => {
                    client.project_diff(old, new, &[], &[], false).unwrap();
                }
                RemoteCommand::ProjectMeta { project } => {
                    project_meta_for_read(&client, project).unwrap();
                }
                RemoteCommand::PackageMeta { project, package } => {
                    package_meta_for_read(&client, project, package).unwrap();
                }
                RemoteCommand::PackageScmsync { project, package } => {
                    let meta = package_meta_for_read(&client, project, package).unwrap();
                    client
                        .package_scmsync_with_obsinfo(meta.scmsync, project, package)
                        .unwrap();
                }
                RemoteCommand::Versions { package } => {
                    client.package_versions(package).unwrap();
                }
                other => panic!(
                    "public-read loop case parsed to a command the loop does not execute: {other:?}"
                ),
            }
        }
    }

    fn full_project_meta() -> ProjectMeta {
        ProjectMeta {
            name: "home:alice".to_string(),
            title: Some("Alice".to_string()),
            description: Some("Home project".to_string()),
            url: Some("https://example.org".to_string()),
            scmsync: None,
            devel: Some("openSUSE:Factory".to_string()),
            persons: vec![NamedRole {
                name: "alice".to_string(),
                role: "maintainer".to_string(),
                email: None,
                realname: None,
            }],
            groups: vec![NamedRole {
                name: "factory".to_string(),
                role: "reviewer".to_string(),
                email: None,
                realname: None,
            }],
            repositories: vec![Repository {
                name: "standard".to_string(),
                arch: vec!["x86_64".to_string(), "aarch64".to_string()],
                paths: vec![("openSUSE:Factory".to_string(), "standard".to_string())],
                rebuild: Some("local".to_string()),
                block: Some("all".to_string()),
                linkedbuild: Some("all".to_string()),
                downloads: vec![RepositoryDownload {
                    arch: Some("x86_64".to_string()),
                    url: "https://example.org/repo".to_string(),
                    repotype: Some("rpmmd".to_string()),
                    archfilter: None,
                    pubkey: None,
                    master: Some(DownloadMaster {
                        url: "https://example.org/master".to_string(),
                        sslfingerprint: Some("AA:BB".to_string()),
                    }),
                }],
                release_targets: vec![ReleaseTarget {
                    project: "openSUSE:Factory".to_string(),
                    repository: "snapshot".to_string(),
                    trigger: Some("manual".to_string()),
                }],
                hostsystem: vec![("openSUSE:Factory".to_string(), "standard".to_string())],
            }],
        }
    }

    #[test]
    fn repository_json_carries_the_full_shape() {
        let meta = full_project_meta();
        let payload = project_meta_json(&meta);
        let repo = &payload["repositories"][0];
        assert_eq!(repo["rebuild"], "local");
        assert_eq!(repo["block"], "all");
        assert_eq!(repo["linkedbuild"], "all");
        assert_eq!(repo["downloads"][0]["url"], "https://example.org/repo");
        assert_eq!(repo["downloads"][0]["repotype"], "rpmmd");
        assert_eq!(repo["downloads"][0]["master"]["sslfingerprint"], "AA:BB");
        assert_eq!(repo["release_targets"][0]["trigger"], "manual");
        assert_eq!(repo["hostsystem"][0]["project"], "openSUSE:Factory");
    }

    #[test]
    fn project_meta_json_round_trips_through_the_file() {
        // The get side and the whole-file set side agree: the
        // emitted JSON parses back to the meta it came from, with
        // no field dropped.
        let meta = full_project_meta();
        let text = serde_json::to_string(&project_meta_json(&meta)).unwrap();
        let parsed = project_meta_from_json(&text).unwrap();
        assert_eq!(parsed, meta);
    }

    #[test]
    fn read_project_meta_file_parses_the_typed_json() {
        let path = write_temp_meta_file(
            r#"{"name": "home:alice", "title": "Alice",
            "description": "Home project", "url": "https://example.org",
            "scmsync": null, "devel": "openSUSE:Factory",
            "persons": [{"name": "alice", "role": "maintainer", "email": null}],
            "groups": [{"name": "factory", "role": "reviewer", "email": null}],
            "repositories": [{"name": "standard",
            "arch": ["x86_64", "aarch64"],
            "paths": [{"project": "openSUSE:Factory", "repository": "standard"}],
            "rebuild": "local", "block": "all", "linkedbuild": "all",
            "downloads": [{"arch": "x86_64", "url": "https://example.org/repo",
            "repotype": "rpmmd", "archfilter": null, "pubkey": null,
            "master": {"url": "https://example.org/master", "sslfingerprint": "AA:BB"}}],
            "release_targets": [{"project": "openSUSE:Factory", "repository": "snapshot", "trigger": "manual"}],
            "hostsystem": [{"project": "openSUSE:Factory", "repository": "standard"}]}]}"#,
        );
        let meta = read_project_meta_file(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(meta, full_project_meta());
    }

    #[test]
    fn project_meta_from_json_rejects_blank_required_strings() {
        // A blank required string is a misspelling of absent: the
        // live write rejects it, so the parse must too — otherwise
        // a dry run reports success for a file the live write
        // refuses.
        for json in [
            r#"{"name": " ", "title": null}"#,
            r#"{"name": "home:alice", "repositories": [{"name": "", "arch": []}]}"#,
            r#"{"name": "home:alice", "repositories": [{"name": "standard", "downloads": [{"arch": "x86_64", "url": " ", "repotype": "rpmmd"}]}]}"#,
            r#"{"name": "home:alice", "repositories": [{"name": "standard", "downloads": [{"arch": "x86_64", "url": "https://example.org/repo", "repotype": "rpmmd", "master": {"url": ""}}]}]}"#,
        ] {
            let err = project_meta_from_json(json).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidInput);
            assert!(err.context.contains("must not be blank"), "{}", err.context);
        }
    }

    #[test]
    fn project_meta_from_json_rejects_a_blank_download_arch_repotype_or_arch() {
        // The download arch and repotype are optional in the JSON
        // shape but required by the live write, and a repository
        // arch entry must be a valid name live: blank is a
        // misspelling of absent in all three.
        for json in [
            r#"{"name": "home:alice", "repositories": [{"name": "standard", "downloads": [{"arch": " ", "url": "https://example.org/repo", "repotype": "rpmmd"}]}]}"#,
            r#"{"name": "home:alice", "repositories": [{"name": "standard", "downloads": [{"arch": "x86_64", "url": "https://example.org/repo", "repotype": ""}]}]}"#,
            r#"{"name": "home:alice", "repositories": [{"name": "standard", "arch": [""]}]}"#,
        ] {
            let err = project_meta_from_json(json).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidInput);
            assert!(err.context.contains("must not be blank"), "{}", err.context);
        }
    }

    #[test]
    fn project_meta_from_json_rejects_an_unknown_download_repotype() {
        // A repotype outside the server's enumeration fails the
        // live write, so the parse refuses it — otherwise a dry-run
        // reports success for a file the live write refuses.
        let err = project_meta_from_json(
            r#"{"name": "home:alice", "repositories": [{"name": "standard", "downloads": [{"arch": "x86_64", "url": "https://example.org/repo", "repotype": "banana"}]}]}"#,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.context.contains("is not one of"), "{}", err.context);
    }

    #[test]
    fn project_meta_from_json_reads_a_blank_repository_flag_as_absent() {
        // The XML side filters blank attributes, so a
        // whitespace-only flag reads as absent in JSON too — not
        // as Some(" ").
        let meta = project_meta_from_json(
            r#"{"name": "home:alice", "repositories": [{"name": "standard",
            "arch": ["x86_64"],
            "paths": [{"project": "openSUSE:Factory", "repository": "standard"}],
            "rebuild": " ", "block": "", "linkedbuild": null}]}"#,
        )
        .unwrap();
        let repository = &meta.repositories[0];
        assert!(repository.rebuild.is_none());
        assert!(repository.block.is_none());
        assert!(repository.linkedbuild.is_none());
    }

    #[test]
    fn project_meta_from_json_reads_blank_optional_strings_as_absent() {
        // The XML side filters blank attributes, so a
        // whitespace-only optional string reads as absent in JSON
        // too — not as Some(" ").
        let meta = project_meta_from_json(
            r#"{"name": "home:alice", "url": " ", "scmsync": " ", "devel": " ",
            "repositories": [{"name": "standard",
            "downloads": [{"url": "https://example.com", "archfilter": " ", "pubkey": " ",
            "master": {"url": "https://master.example.com", "sslfingerprint": " "}}],
            "release_targets": [{"project": "openSUSE:Leap:15.6", "repository": "standard", "trigger": " "}]}]}"#,
        )
        .unwrap();
        assert!(meta.url.is_none());
        assert!(meta.scmsync.is_none());
        assert!(meta.devel.is_none());
        let repository = &meta.repositories[0];
        let download = &repository.downloads[0];
        assert!(download.archfilter.is_none());
        assert!(download.pubkey.is_none());
        assert!(download.master.as_ref().unwrap().sslfingerprint.is_none());
        assert!(repository.release_targets[0].trigger.is_none());
    }

    #[test]
    fn package_meta_from_json_reads_blank_url_and_scmsync_as_absent() {
        // The XML side filters blank attributes, so a
        // whitespace-only optional string reads as absent in JSON
        // too — not as Some(" ").
        let meta = package_meta_from_json(
            r#"{"name": "foo", "project": "home:alice", "url": " ", "scmsync": " "}"#,
        )
        .unwrap();
        assert!(meta.url.is_none());
        assert!(meta.scmsync.is_none());
    }

    #[test]
    fn project_meta_from_json_rejects_a_repository_flag_outside_its_enumeration() {
        // A flag outside the server's enumeration fails the live
        // write, so the parse refuses it — otherwise a dry-run
        // reports success for a file the live write refuses.
        for (json, field) in [
            (
                r#"{"name": "home:alice", "repositories": [{"name": "standard", "rebuild": "banana"}]}"#,
                "rebuild",
            ),
            (
                r#"{"name": "home:alice", "repositories": [{"name": "standard", "block": "sometimes"}]}"#,
                "block",
            ),
            (
                r#"{"name": "home:alice", "repositories": [{"name": "standard", "linkedbuild": "everywhere"}]}"#,
                "linkedbuild",
            ),
        ] {
            let err = project_meta_from_json(json).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidInput, "{field}");
            assert!(err.context.contains("is not one of"), "{}", err.context);
        }
    }

    #[test]
    fn project_meta_from_json_rejects_an_invalid_repository_name_or_arch() {
        for (json, needle) in [
            (
                r#"{"name": "home:alice", "repositories": [{"name": "bad name", "arch": ["x86_64"]}]}"#,
                "is not a valid OBS name",
            ),
            (
                r#"{"name": "home:alice", "repositories": [{"name": "standard", "arch": ["bad arch"]}]}"#,
                "is not a valid OBS name",
            ),
            (
                r#"{"name": "home:alice", "repositories": [{"name": "standard", "arch": ["x86_64", "X86_64"]}]}"#,
                "duplicate architecture",
            ),
        ] {
            let err = project_meta_from_json(json).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidInput, "{json}");
            assert!(err.context.contains(needle), "{}", err.context);
        }
    }

    #[test]
    fn read_project_meta_file_rejects_an_unknown_json_field() {
        // A typo'd field must not silently drop data.
        let path = write_temp_meta_file(r#"{"name": "home:alice", "bogus": "Alice"}"#);
        let err = read_project_meta_file(&path).unwrap_err();
        let _ = std::fs::remove_file(&path);
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.context.contains("unknown field \"bogus\""),
            "{}",
            err.context
        );
    }

    #[test]
    fn read_project_meta_file_rejects_json_with_the_wrong_type() {
        let path = write_temp_meta_file(r#"{"name": 42}"#);
        let err = read_project_meta_file(&path).unwrap_err();
        let _ = std::fs::remove_file(&path);
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.context.contains("field \"name\" must be a string"),
            "{}",
            err.context
        );
    }

    #[test]
    fn read_package_meta_file_parses_the_typed_json() {
        let path = write_temp_meta_file(
            r#"{"name": "vim", "project": "home:alice", "title": "Vim",
            "description": null, "url": "https://example.org/vim",
            "scmsync": null, "releasename": "vim",
            "devel": {"project": "devel:languages:vim", "package": "vim"},
            "persons": [{"name": "alice", "role": "maintainer", "email": null}],
            "groups": [],
            "build": [{"enabled": false, "repository": "openSUSE_Leap_15.6", "arch": null},
                      {"enabled": true, "repository": null, "arch": "x86_64"}]}"#,
        );
        let meta = read_package_meta_file(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(meta.name, "vim");
        assert_eq!(meta.project, "home:alice");
        assert_eq!(meta.title.as_deref(), Some("Vim"));
        assert_eq!(meta.url.as_deref(), Some("https://example.org/vim"));
        assert_eq!(meta.releasename.as_deref(), Some("vim"));
        assert_eq!(
            meta.devel,
            Some(("devel:languages:vim".to_string(), "vim".to_string()))
        );
        assert_eq!(meta.persons.len(), 1);
        assert_eq!(meta.persons[0].name, "alice");
        assert_eq!(meta.build.len(), 2);
        assert!(!meta.build[0].enabled);
        assert_eq!(
            meta.build[0].repository.as_deref(),
            Some("openSUSE_Leap_15.6")
        );
        assert_eq!(meta.build[0].arch, None);
        assert!(meta.build[1].enabled);
        assert_eq!(meta.build[1].repository, None);
        assert_eq!(meta.build[1].arch.as_deref(), Some("x86_64"));
        // The emitted JSON parses back to the same meta: a get
        // round-trips into a whole-file set without dropping a field.
        let round_tripped = package_meta_from_json(&package_meta_json(&meta).to_string()).unwrap();
        assert_eq!(round_tripped, meta);
    }

    #[test]
    fn read_package_meta_file_rejects_an_ungrantable_json_role() {
        // The XML file path refuses role="admin"; the JSON path
        // must refuse it too instead of letting it reach the PUT.
        let path = write_temp_meta_file(
            r#"{"name": "vim", "project": "home:alice",
            "persons": [{"name": "alice", "role": "admin", "email": null}],
            "groups": [], "build": []}"#,
        );
        let err = read_package_meta_file(&path).unwrap_err();
        let _ = std::fs::remove_file(&path);
        assert!(
            err.context.contains("invalid OBS role \"admin\""),
            "{}",
            err.context
        );
    }

    #[test]
    fn read_package_meta_file_rejects_a_project_json_document() {
        let path =
            write_temp_meta_file(r#"{"name": "home:alice", "title": "Alice", "repositories": []}"#);
        let err = read_package_meta_file(&path).unwrap_err();
        let _ = std::fs::remove_file(&path);
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert_eq!(
            err.context,
            format!(
                "cannot parse meta file {}: the file holds project meta, not package meta",
                path.display()
            )
        );
    }

    #[test]
    fn read_package_meta_file_rejects_an_invalid_json_role_name() {
        let path = write_temp_meta_file(
            r#"{"name": "vim", "project": "home:alice",
            "persons": [{"name": "not a name", "role": "maintainer", "email": null}],
            "groups": [], "build": []}"#,
        );
        let err = read_package_meta_file(&path).unwrap_err();
        let _ = std::fs::remove_file(&path);
        assert!(
            err.context.contains("invalid OBS person name"),
            "{}",
            err.context
        );
    }

    #[test]
    fn read_package_meta_file_rejects_a_non_null_json_role_email() {
        // OBS meta never persists a role email, so a JSON file
        // carrying one is not a faithful typed-meta document.
        let path = write_temp_meta_file(
            r#"{"name": "vim", "project": "home:alice",
            "persons": [{"name": "alice", "role": "maintainer", "email": "alice@example.com"}],
            "groups": [], "build": []}"#,
        );
        let err = read_package_meta_file(&path).unwrap_err();
        let _ = std::fs::remove_file(&path);
        assert!(err.context.contains("never persisted"), "{}", err.context);
    }

    #[test]
    fn read_package_meta_file_rejects_a_blank_json_build_flag_scope() {
        let path = write_temp_meta_file(
            r#"{"name": "vim", "project": "home:alice",
            "persons": [], "groups": [],
            "build": [{"enabled": false, "repository": "", "arch": null}]}"#,
        );
        let err = read_package_meta_file(&path).unwrap_err();
        let _ = std::fs::remove_file(&path);
        assert!(err.context.contains("must not be blank"), "{}", err.context);
        let path = write_temp_meta_file(
            r#"{"name": "vim", "project": "home:alice",
            "persons": [], "groups": [],
            "build": [{"enabled": false, "repository": null, "arch": " "}]}"#,
        );
        let err = read_package_meta_file(&path).unwrap_err();
        let _ = std::fs::remove_file(&path);
        assert!(err.context.contains("must not be blank"), "{}", err.context);
    }

    #[test]
    fn set_project_meta_result_names_the_file_in_the_result_line() {
        let meta = sample_project_meta();
        let (_, text) =
            set_project_meta_result(&meta, &["from-file: meta.xml".to_string()], true, None);
        assert!(text
            .contains("dry-run: would set project meta of openSUSE:Factory (from-file: meta.xml)"));
    }

    #[test]
    fn set_package_meta_result_names_the_file_in_the_result_line() {
        let meta = PackageMeta {
            name: "vim".to_string(),
            project: "P".to_string(),
            title: Some("Vim".to_string()),
            description: None,
            url: None,
            scmsync: None,
            releasename: None,
            devel: None,
            persons: vec![],
            groups: vec![],
            build: vec![],
        };
        let (_, text) =
            set_package_meta_result(&meta, &["from-file: meta.xml".to_string()], false, None);
        assert!(text.contains("set package meta of P/vim (from-file: meta.xml)"));
    }

    #[test]
    fn plan_project_removals_dedupes_a_repeated_login() {
        let mut meta = sample_project_meta();
        meta.persons.push(NamedRole {
            name: "bob".to_string(),
            role: "maintainer".to_string(),
            email: None,
            realname: None,
        });
        assert_eq!(
            plan_project_removals(
                "openSUSE:Factory",
                &meta,
                &["alice".to_string(), "alice".to_string()],
                &[]
            )
            .unwrap(),
            vec![("alice".to_string(), vec!["maintainer".to_string()])]
        );
    }

    #[test]
    fn plan_project_removals_allows_a_handover_in_one_call() {
        let meta = sample_project_meta();
        // alice is the only maintainer, but bob is granted the
        // maintainer role in the same call: the end state keeps one.
        let adds = vec![RoleGrant::person("bob", "maintainer")];
        assert_eq!(
            plan_project_removals("openSUSE:Factory", &meta, &["alice".to_string()], &adds)
                .unwrap(),
            vec![("alice".to_string(), vec!["maintainer".to_string()])]
        );
    }

    #[test]
    fn plan_project_removals_refuses_when_every_maintainer_leaves() {
        let mut meta = sample_project_meta();
        meta.persons.push(NamedRole {
            name: "bob".to_string(),
            role: "maintainer".to_string(),
            email: None,
            realname: None,
        });
        // Removing both maintainers leaves none, even though each
        // removal alone looks fine against the current meta.
        assert!(plan_project_removals(
            "openSUSE:Factory",
            &meta,
            &["alice".to_string(), "bob".to_string()],
            &[]
        )
        .is_err());
        // A maintainer grant to a person being removed does not cure
        // it: the removal runs before that grant could apply.
        let adds = vec![RoleGrant::person("alice", "maintainer")];
        assert!(plan_project_removals(
            "openSUSE:Factory",
            &meta,
            &["alice".to_string(), "bob".to_string()],
            &adds
        )
        .is_err());
    }

    #[test]
    fn plan_project_removals_refuses_a_sole_maintainer_moving_to_another_role() {
        let meta = sample_project_meta();
        // alice is the only maintainer: removing her to grant her a
        // reviewer role instead would leave no maintainer.
        let adds = vec![RoleGrant::person("alice", "reviewer")];
        assert!(
            plan_project_removals("openSUSE:Factory", &meta, &["alice".to_string()], &adds)
                .is_err()
        );
    }

    #[test]
    fn plan_project_removals_refuses_a_sole_maintainer_regranting_themselves() {
        let meta = sample_project_meta();
        // alice is the only maintainer: granting the maintainer role
        // back to herself in the same call does not keep one — the
        // removal runs before that grant could apply — so the
        // refusal stands, and names the cure.
        let adds = vec![RoleGrant::person("alice", "maintainer")];
        let err = plan_project_removals("openSUSE:Factory", &meta, &["alice".to_string()], &adds)
            .unwrap_err();
        assert!(err.context.contains("someone who is not being removed"));
    }

    #[test]
    fn plan_package_removals_dedupes_a_repeated_login() {
        let meta = PackageMeta {
            name: "vim".to_string(),
            project: "P".to_string(),
            title: None,
            description: None,
            url: None,
            scmsync: None,
            releasename: None,
            devel: None,
            persons: vec![NamedRole {
                name: "alice".to_string(),
                role: "maintainer".to_string(),
                email: None,
                realname: None,
            }],
            groups: vec![],
            build: vec![],
        };
        assert_eq!(
            plan_package_removals(
                "P",
                "vim",
                &meta,
                &["alice".to_string(), "alice".to_string()]
            )
            .unwrap(),
            vec![("alice".to_string(), vec!["maintainer".to_string()])]
        );
    }

    #[test]
    fn parse_set_project_meta_person_flags() {
        let parsed = parse(&[
            "geectl",
            "remote",
            "set-project-meta",
            "P",
            "--add-person",
            "alice:maintainer",
            "--remove-person",
            "bob",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::SetProjectMeta {
                add_person,
                remove_person,
                ..
            } if add_person == vec!["alice:maintainer".to_string()]
                && remove_person == vec!["bob".to_string()]
        ));
        let parsed = parse(&[
            "geectl",
            "remote",
            "set-package-meta",
            "P",
            "K",
            "--add-person",
            "alice:bugowner",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::SetPackageMeta {
                add_person,
                remove_person,
                ..
            } if add_person == vec!["alice:bugowner".to_string()] && remove_person.is_empty()
        ));
    }

    #[test]
    fn set_project_meta_result_carries_meta_and_fields_in_both_formats() {
        let meta = sample_project_meta();
        let fields = vec!["title: Factory".to_string()];
        let (payload, text) = set_project_meta_result(&meta, &fields, true, None);
        assert_eq!(payload["name"], "openSUSE:Factory");
        assert_eq!(payload["title"], "Factory");
        assert_eq!(payload["dry_run"], true);
        // The dry-run payload drops null and empty-array keys.
        assert!(payload.get("scmsync").is_none());
        assert!(payload.get("devel").is_none());
        assert!(payload.get("groups").is_none());
        let (payload, live_text) = set_project_meta_result(&meta, &fields, false, None);
        assert_eq!(payload["scmsync"], serde_json::Value::Null);
        assert_eq!(payload["groups"], json!([]));
        assert_eq!(
            live_text,
            "project: openSUSE:Factory\ndry_run: false\nset project meta of openSUSE:Factory (title: Factory)"
        );
        assert_eq!(
            text,
            "project: openSUSE:Factory\ndry_run: true\ndry-run: would set project meta of openSUSE:Factory (title: Factory)"
        );
    }

    #[test]
    fn set_package_meta_result_carries_meta_and_fields_in_both_formats() {
        let meta = PackageMeta {
            name: "vim".to_string(),
            project: "openSUSE:Factory".to_string(),
            title: Some("Vi Improved".to_string()),
            description: None,
            url: None,
            scmsync: None,
            releasename: None,
            devel: None,
            persons: vec![],
            groups: vec![],
            build: vec![],
        };
        let fields = vec!["title: Vi Improved".to_string()];
        let (payload, text) = set_package_meta_result(&meta, &fields, true, None);
        assert_eq!(payload["project"], "openSUSE:Factory");
        assert_eq!(payload["name"], "vim");
        assert_eq!(payload["title"], "Vi Improved");
        assert_eq!(payload["dry_run"], true);
        // The dry-run payload drops null and empty-array keys.
        assert!(payload.get("scmsync").is_none());
        assert!(payload.get("devel").is_none());
        assert!(payload.get("groups").is_none());
        assert_eq!(
            text,
            "project: openSUSE:Factory package: vim\ndry_run: true\ndry-run: would set package meta of openSUSE:Factory/vim (title: Vi Improved)"
        );
        let (payload, live_text) = set_package_meta_result(&meta, &fields, false, None);
        assert_eq!(payload["dry_run"], false);
        assert_eq!(payload["scmsync"], serde_json::Value::Null);
        assert_eq!(payload["groups"], json!([]));
        assert_eq!(
            live_text,
            "project: openSUSE:Factory package: vim\ndry_run: false\nset package meta of openSUSE:Factory/vim (title: Vi Improved)"
        );
    }

    #[test]
    fn update_package_meta_from_spec_result_states_the_update_in_both_formats() {
        let (payload, text) = update_package_meta_from_spec_result(
            "P",
            "vim",
            &Some("vim.spec".to_string()),
            true,
            None,
        );
        assert_eq!(payload["project"], "P");
        assert_eq!(payload["package"], "vim");
        assert_eq!(payload["spec"], "vim.spec");
        assert_eq!(payload["dry_run"], true);
        assert_eq!(
            text,
            "project: P package: vim\ndry_run: true\ndry-run: would update package meta of P/vim from spec vim.spec"
        );
        let (payload, live_text) =
            update_package_meta_from_spec_result("P", "vim", &None, false, None);
        assert_eq!(payload["dry_run"], false);
        assert_eq!(payload["spec"], serde_json::Value::Null);
        assert_eq!(
            live_text,
            "project: P package: vim\ndry_run: false\nupdated package meta of P/vim from the spec file"
        );
    }

    #[test]
    fn delete_package_result_carries_force_in_both_formats() {
        let (payload, text) = delete_package_result(
            "P",
            "K",
            &DeletePackageOptions {
                force: true,
                message: Some("cleanup".to_string()),
            },
            false,
            None,
        );
        assert_eq!(payload["project"], "P");
        assert_eq!(payload["package"], "K");
        assert_eq!(payload["force"], true);
        assert_eq!(payload["message"], "cleanup");
        assert_eq!(payload["dry_run"], false);
        assert!(!text.contains("cleanup"));
        assert_eq!(
            text,
            "project: P package: K\ndry_run: false\ndeleted package K from project P (force)"
        );
        let (payload, text) = delete_package_result(
            "P",
            "K",
            &DeletePackageOptions::default(),
            true,
            Some(vec!["[dry-run] would: delete package P/K".to_string()]),
        );
        assert_eq!(payload["force"], false);
        assert_eq!(payload["message"], Value::Null);
        assert_eq!(payload["dry_run"], true);
        assert_eq!(payload["plan"][0], "[dry-run] would: delete package P/K");
        assert_eq!(
            text,
            "project: P package: K\ndry_run: true\ndry-run: would delete package K from project P\n[dry-run] would: delete package P/K"
        );
    }

    #[test]
    fn delete_project_parses_options() {
        let parsed = parse(&["geectl", "remote", "delete-project", "P"]);
        assert!(matches!(
            parsed,
            RemoteCommand::DeleteProject {
                recursive: false,
                force: false,
                comment: None,
                ..
            }
        ));
        let parsed = parse(&[
            "geectl",
            "remote",
            "delete-project",
            "P",
            "--recursive",
            "--force",
            "--comment",
            "cleanup",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::DeleteProject {
                recursive: true,
                force: true,
                comment: Some(comment),
                ..
            } if comment == "cleanup"
        ));
    }

    #[test]
    fn delete_project_result_carries_options_in_both_formats() {
        let (payload, text) = delete_project_result(
            "P",
            &DeleteProjectOptions {
                recursive: true,
                force: true,
                comment: Some("cleanup".to_string()),
            },
            false,
            None,
        );
        assert_eq!(payload["project"], "P");
        assert_eq!(payload["recursive"], true);
        assert_eq!(payload["force"], true);
        assert_eq!(payload["comment"], "cleanup");
        assert_eq!(payload["dry_run"], false);
        assert!(!text.contains("cleanup"));
        assert_eq!(
            text,
            "project: P\ndry_run: false\ndeleted project P (recursive, force)"
        );
        let (payload, text) = delete_project_result(
            "P",
            &DeleteProjectOptions::default(),
            true,
            Some(vec!["[dry-run] would: delete project P".to_string()]),
        );
        assert_eq!(payload["recursive"], false);
        assert_eq!(payload["force"], false);
        assert_eq!(payload["comment"], Value::Null);
        assert_eq!(payload["dry_run"], true);
        assert_eq!(payload["plan"][0], "[dry-run] would: delete project P");
        assert_eq!(
            text,
            "project: P\ndry_run: true\ndry-run: would delete project P\n[dry-run] would: delete project P"
        );
    }

    #[test]
    fn undelete_package_parses_positionals() {
        assert!(matches!(
            parse(&["geectl", "remote", "undelete-package", "P", "K"]),
            RemoteCommand::UndeletePackage { force: false, .. }
        ));
        assert!(matches!(
            parse(&["geectl", "remote", "undelete-package", "P", "K", "--force"]),
            RemoteCommand::UndeletePackage { force: true, .. }
        ));
    }

    #[test]
    fn undelete_package_result_carries_coordinates_in_both_formats() {
        let (payload, text) = undelete_package_result("P", "K", false, None);
        assert_eq!(payload["project"], "P");
        assert_eq!(payload["package"], "K");
        assert_eq!(payload["dry_run"], false);
        assert_eq!(
            text,
            "project: P package: K\ndry_run: false\nrestored deleted package K in project P"
        );
        let (payload, text) = undelete_package_result(
            "P",
            "K",
            true,
            Some(vec![
                "[dry-run] would: restore deleted package P/K".to_string()
            ]),
        );
        assert_eq!(payload["dry_run"], true);
        assert_eq!(
            payload["plan"][0],
            "[dry-run] would: restore deleted package P/K"
        );
        assert_eq!(
            text,
            "project: P package: K\ndry_run: true\ndry-run: would restore deleted package K in project P\n[dry-run] would: restore deleted package P/K"
        );
    }

    #[test]
    fn undelete_project_parses_positional() {
        assert!(matches!(
            parse(&["geectl", "remote", "undelete-project", "P"]),
            RemoteCommand::UndeleteProject { .. }
        ));
    }

    #[test]
    fn undelete_project_result_carries_project_in_both_formats() {
        let (payload, text) = undelete_project_result("P", false, None);
        assert_eq!(payload["project"], "P");
        assert_eq!(payload["dry_run"], false);
        assert_eq!(
            text,
            "project: P\ndry_run: false\nrestored deleted project P"
        );
        let (payload, text) = undelete_project_result(
            "P",
            true,
            Some(vec![
                "[dry-run] would: restore deleted project P".to_string()
            ]),
        );
        assert_eq!(payload["dry_run"], true);
        assert_eq!(
            payload["plan"][0],
            "[dry-run] would: restore deleted project P"
        );
        assert_eq!(
            text,
            "project: P\ndry_run: true\ndry-run: would restore deleted project P\n[dry-run] would: restore deleted project P"
        );
    }

    #[test]
    fn aggregate_package_parses_source_target_and_options() {
        let parsed = parse(&[
            "geectl",
            "remote",
            "aggregate-package",
            "SP",
            "SK",
            "TP",
            "TK",
            "--repository-map",
            "standard=standard",
            "--repository-map",
            "ports=ports",
            "--no-sources",
            "--disable-publish",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::AggregatePackage {
                repository_map,
                no_sources: true,
                disable_publish: true,
                ..
            } if repository_map == vec!["standard=standard", "ports=ports"]
        ));
        assert!(matches!(
            parse(&["geectl", "remote", "aggregate-package", "SP", "SK", "TP", "TK"]),
            RemoteCommand::AggregatePackage {
                repository_map,
                no_sources: false,
                disable_publish: false,
                ..
            } if repository_map.is_empty()
        ));
    }

    #[test]
    fn repository_map_splits_on_the_first_equals() {
        assert_eq!(
            parse_repository_map(&["standard=standard".to_string()]).unwrap(),
            vec![("standard".to_string(), "standard".to_string())]
        );
        assert!(parse_repository_map(&["no-equals".to_string()]).is_err());
        assert!(parse_repository_map(&["=standard".to_string()]).is_err());
        assert!(parse_repository_map(&["standard=".to_string()]).is_err());
    }

    #[test]
    fn aggregate_package_result_carries_options_in_both_formats() {
        let options = AggregateOptions {
            repository_map: vec![
                ("standard".to_string(), "standard".to_string()),
                ("ports".to_string(), "ports".to_string()),
            ],
            no_sources: true,
            disable_publish: true,
        };
        let (payload, text) =
            aggregate_package_result("SP", "SK", "TP", "TK", &options, false, None);
        assert_eq!(payload["source_project"], "SP");
        assert_eq!(payload["source_package"], "SK");
        assert_eq!(payload["target_project"], "TP");
        assert_eq!(payload["target_package"], "TK");
        assert_eq!(payload["repository_map"][0]["source"], "standard");
        assert_eq!(payload["repository_map"][1]["target"], "ports");
        assert_eq!(payload["no_sources"], true);
        assert_eq!(payload["disable_publish"], true);
        assert_eq!(payload["dry_run"], false);
        assert_eq!(
            text,
            "source: SP/SK target: TP/TK\ndry_run: false\naggregated package SP/SK into TP/TK (no sources, publish disabled, 2 repository mappings)"
        );
        let (payload, text) = aggregate_package_result(
            "SP",
            "SK",
            "TP",
            "TK",
            &AggregateOptions::default(),
            true,
            Some(vec![
                "[dry-run] would: aggregate package SP/SK into TP/TK".to_string()
            ]),
        );
        assert_eq!(payload["repository_map"], json!([]));
        assert_eq!(payload["no_sources"], false);
        assert_eq!(payload["disable_publish"], false);
        assert_eq!(payload["dry_run"], true);
        assert_eq!(
            payload["plan"][0],
            "[dry-run] would: aggregate package SP/SK into TP/TK"
        );
        assert_eq!(
            text,
            "source: SP/SK target: TP/TK\ndry_run: true\ndry-run: would aggregate package SP/SK into TP/TK\n[dry-run] would: aggregate package SP/SK into TP/TK"
        );
    }

    #[test]
    fn release_package_parses_all_options() {
        let parsed = parse(&["geectl", "remote", "release-package", "P", "K"]);
        assert!(matches!(
            parsed,
            RemoteCommand::ReleasePackage {
                repository: None,
                arch: None,
                target_project: None,
                target_repository: None,
                set_release: None,
                no_delay: false,
                ..
            }
        ));
        let parsed = parse(&[
            "geectl",
            "remote",
            "release-package",
            "P",
            "K",
            "--repository",
            "standard",
            "--arch",
            "x86_64",
            "--target-project",
            "TP",
            "--target-repository",
            "TR",
            "--set-release",
            "1.0",
            "--no-delay",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::ReleasePackage {
                repository: Some(repository),
                arch: Some(arch),
                target_project: Some(target_project),
                target_repository: Some(target_repository),
                set_release: Some(set_release),
                no_delay: true,
                ..
            } if repository == "standard"
                && arch == "x86_64"
                && target_project == "TP"
                && target_repository == "TR"
                && set_release == "1.0"
        ));
    }

    #[test]
    fn release_package_result_carries_options_in_both_formats() {
        let options = ReleaseOptions {
            repository: Some("standard".to_string()),
            architecture: Some("x86_64".to_string()),
            target_project: Some("TP".to_string()),
            target_repository: Some("TR".to_string()),
            set_release: Some("1.0".to_string()),
            no_delay: true,
        };
        let (payload, text) = release_package_result("P", "K", &options, false, None);
        assert_eq!(payload["project"], "P");
        assert_eq!(payload["package"], "K");
        assert_eq!(payload["repository"], "standard");
        assert_eq!(payload["architecture"], "x86_64");
        assert_eq!(payload["target_project"], "TP");
        assert_eq!(payload["target_repository"], "TR");
        assert_eq!(payload["set_release"], "1.0");
        assert_eq!(payload["no_delay"], true);
        assert_eq!(payload["dry_run"], false);
        assert_eq!(
            text,
            "project: P package: K\ndry_run: false\nreleased package K in project P (repository standard, architecture x86_64, to TP/TR, release tag 1.0, no delay)"
        );
        let (payload, text) = release_package_result(
            "P",
            "K",
            &ReleaseOptions::default(),
            true,
            Some(vec!["[dry-run] would: release package P/K".to_string()]),
        );
        assert_eq!(payload["repository"], Value::Null);
        assert_eq!(payload["architecture"], Value::Null);
        assert_eq!(payload["target_project"], Value::Null);
        assert_eq!(payload["target_repository"], Value::Null);
        assert_eq!(payload["set_release"], Value::Null);
        assert_eq!(payload["no_delay"], false);
        assert_eq!(payload["dry_run"], true);
        assert_eq!(payload["plan"][0], "[dry-run] would: release package P/K");
        assert_eq!(
            text,
            "project: P package: K\ndry_run: true\ndry-run: would release package K in project P\n[dry-run] would: release package P/K"
        );
    }

    #[test]
    fn release_project_parses_all_options() {
        let parsed = parse(&["geectl", "remote", "release-project", "P"]);
        assert!(matches!(
            parsed,
            RemoteCommand::ReleaseProject {
                repository: None,
                arch: None,
                target_project: None,
                target_repository: None,
                set_release: None,
                no_delay: false,
                ..
            }
        ));
        let parsed = parse(&[
            "geectl",
            "remote",
            "release-project",
            "P",
            "--repository",
            "standard",
            "--arch",
            "x86_64",
            "--target-project",
            "TP",
            "--target-repository",
            "TR",
            "--set-release",
            "1.0",
            "--no-delay",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::ReleaseProject {
                repository: Some(repository),
                arch: Some(arch),
                target_project: Some(target_project),
                target_repository: Some(target_repository),
                set_release: Some(set_release),
                no_delay: true,
                ..
            } if repository == "standard"
                && arch == "x86_64"
                && target_project == "TP"
                && target_repository == "TR"
                && set_release == "1.0"
        ));
    }

    #[test]
    fn release_project_result_carries_options_in_both_formats() {
        let options = ReleaseOptions {
            repository: Some("standard".to_string()),
            architecture: Some("x86_64".to_string()),
            target_project: Some("TP".to_string()),
            target_repository: Some("TR".to_string()),
            set_release: Some("1.0".to_string()),
            no_delay: true,
        };
        let (payload, text) = release_project_result("P", &options, false, None);
        assert_eq!(payload["project"], "P");
        assert_eq!(payload["repository"], "standard");
        assert_eq!(payload["architecture"], "x86_64");
        assert_eq!(payload["target_project"], "TP");
        assert_eq!(payload["target_repository"], "TR");
        assert_eq!(payload["set_release"], "1.0");
        assert_eq!(payload["no_delay"], true);
        assert_eq!(payload["dry_run"], false);
        assert_eq!(
            text,
            "project: P\ndry_run: false\nreleased project P (repository standard, architecture x86_64, to TP/TR, release tag 1.0, no delay)"
        );
        let (payload, text) = release_project_result(
            "P",
            &ReleaseOptions::default(),
            true,
            Some(vec!["[dry-run] would: release project P".to_string()]),
        );
        assert_eq!(payload["repository"], Value::Null);
        assert_eq!(payload["no_delay"], false);
        assert_eq!(payload["dry_run"], true);
        assert_eq!(payload["plan"][0], "[dry-run] would: release project P");
        assert_eq!(
            text,
            "project: P\ndry_run: true\ndry-run: would release project P\n[dry-run] would: release project P"
        );
    }

    #[test]
    fn lock_parses_project_package_and_message() {
        let parsed = parse(&[
            "geectl",
            "remote",
            "lock",
            "P",
            "K",
            "--comment",
            "freeze for release",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::Lock {
                project,
                package: Some(package),
                message: Some(message),
                ..
            } if project == "P" && package == "K" && message == "freeze for release"
        ));
        let parsed = parse(&["geectl", "remote", "lock", "P"]);
        assert!(matches!(
            parsed,
            RemoteCommand::Lock {
                package: None,
                message: None,
                ..
            }
        ));
    }

    #[test]
    fn lock_result_carries_scope_and_message_in_both_formats() {
        let (payload, text) = lock_result("P", Some("K"), Some("freeze"), false, None);
        assert_eq!(payload["project"], "P");
        assert_eq!(payload["package"], "K");
        assert_eq!(payload["message"], "freeze");
        assert_eq!(payload["dry_run"], false);
        assert_eq!(
            text,
            "project: P package: K\ndry_run: false\nlocked package K in project P"
        );
        let (payload, text) = lock_result(
            "P",
            None,
            None,
            true,
            Some(vec!["[dry-run] would: lock project P".to_string()]),
        );
        assert_eq!(payload["package"], Value::Null);
        assert_eq!(payload["message"], Value::Null);
        assert_eq!(payload["dry_run"], true);
        assert_eq!(payload["plan"][0], "[dry-run] would: lock project P");
        assert_eq!(
            text,
            "project: P\ndry_run: true\ndry-run: would lock project P\n[dry-run] would: lock project P"
        );
    }

    #[test]
    fn unlock_parses_project_package_and_message() {
        let parsed = parse(&[
            "geectl",
            "remote",
            "unlock",
            "P",
            "K",
            "--comment",
            "release done",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::Unlock {
                project,
                package: Some(package),
                message,
                ..
            } if project == "P" && package == "K" && message == "release done"
        ));
        // The message is required: without `--message` the parse
        // fails, so no unlock is ever filed comment-free.
        assert!(Cli::try_parse_from(["geectl", "remote", "unlock", "P", "K"]).is_err());
    }

    #[test]
    fn unlock_result_carries_scope_and_message_in_both_formats() {
        let (payload, text) = unlock_result("P", Some("K"), "release done", false, None);
        assert_eq!(payload["project"], "P");
        assert_eq!(payload["package"], "K");
        assert_eq!(payload["message"], "release done");
        assert_eq!(payload["dry_run"], false);
        assert_eq!(
            text,
            "project: P package: K\ndry_run: false\nunlocked package K in project P"
        );
        let (payload, text) = unlock_result(
            "P",
            None,
            "release done",
            true,
            Some(vec!["[dry-run] would: unlock project P".to_string()]),
        );
        assert_eq!(payload["package"], Value::Null);
        assert_eq!(payload["message"], "release done");
        assert_eq!(payload["dry_run"], true);
        assert_eq!(payload["plan"][0], "[dry-run] would: unlock project P");
        assert_eq!(
            text,
            "project: P\ndry_run: true\ndry-run: would unlock project P\n[dry-run] would: unlock project P"
        );
    }

    #[test]
    fn add_channels_parses_project_package_and_modes() {
        let parsed = parse(&["geectl", "remote", "add-channels", "P", "K", "--enable-all"]);
        assert!(matches!(
            parsed,
            RemoteCommand::AddChannels {
                project,
                package: Some(package),
                enable_all: true,
                skip_disabled: false,
                ..
            } if project == "P" && package == "K"
        ));
        let parsed = parse(&["geectl", "remote", "add-channels", "P"]);
        assert!(matches!(
            parsed,
            RemoteCommand::AddChannels {
                package: None,
                enable_all: false,
                skip_disabled: false,
                ..
            }
        ));
        // The modes exclude each other at parse time, like the
        // library refuses them at the call.
        assert!(Cli::try_parse_from([
            "geectl",
            "remote",
            "add-channels",
            "P",
            "--enable-all",
            "--skip-disabled",
        ])
        .is_err());
    }

    #[test]
    fn add_channels_result_carries_scope_and_mode_in_both_formats() {
        let options = AddChannelsOptions {
            enable_all: true,
            ..AddChannelsOptions::default()
        };
        let (payload, text) = add_channels_result("P", Some("K"), &options, false, None);
        assert_eq!(payload["project"], "P");
        assert_eq!(payload["package"], "K");
        assert_eq!(payload["enable_all"], true);
        assert_eq!(payload["skip_disabled"], false);
        assert_eq!(payload["dry_run"], false);
        assert_eq!(
            text,
            "project: P package: K\ndry_run: false\nadded channels to package K in project P (enable all)"
        );
        let (payload, text) = add_channels_result(
            "P",
            None,
            &AddChannelsOptions::default(),
            true,
            Some(vec![
                "[dry-run] would: add channels to project P".to_string()
            ]),
        );
        assert_eq!(payload["package"], Value::Null);
        assert_eq!(payload["enable_all"], false);
        assert_eq!(payload["dry_run"], true);
        assert_eq!(
            payload["plan"][0],
            "[dry-run] would: add channels to project P"
        );
        assert_eq!(
            text,
            "project: P\ndry_run: true\ndry-run: would add channels to project P\n[dry-run] would: add channels to project P"
        );
    }

    #[test]
    fn add_containers_parses_project_package_and_flag() {
        let parsed = parse(&[
            "geectl",
            "remote",
            "add-containers",
            "P",
            "K",
            "--extend-package-names",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::AddContainers {
                project,
                package,
                extend_package_names: true,
                ..
            } if project == "P" && package == "K"
        ));
        let parsed = parse(&["geectl", "remote", "add-containers", "P", "K"]);
        assert!(matches!(
            parsed,
            RemoteCommand::AddContainers {
                extend_package_names: false,
                ..
            }
        ));
        // The package is required: a project-only call fails at
        // parse time, like the server requires the package.
        assert!(Cli::try_parse_from(["geectl", "remote", "add-containers", "P"]).is_err());
    }

    #[test]
    fn add_containers_result_carries_scope_and_flag_in_both_formats() {
        let options = AddContainersOptions {
            extend_package_names: true,
        };
        let (payload, text) = add_containers_result("P", "K", &options, false, None);
        assert_eq!(payload["project"], "P");
        assert_eq!(payload["package"], "K");
        assert_eq!(payload["extend_package_names"], true);
        assert_eq!(payload["dry_run"], false);
        assert_eq!(
            text,
            "project: P package: K\ndry_run: false\nadded containers to package K in project P (extend package names)"
        );
        let (payload, text) = add_containers_result(
            "P",
            "K",
            &AddContainersOptions::default(),
            true,
            Some(vec![
                "[dry-run] would: add containers to package P/K".to_string()
            ]),
        );
        assert_eq!(payload["extend_package_names"], false);
        assert_eq!(payload["dry_run"], true);
        assert_eq!(
            payload["plan"][0],
            "[dry-run] would: add containers to package P/K"
        );
        assert_eq!(
            text,
            "project: P package: K\ndry_run: true\ndry-run: would add containers to package K in project P\n[dry-run] would: add containers to package P/K"
        );
    }

    #[test]
    fn repo_add_requires_arch_and_path() {
        // clap enforces at least one `--arch` and one `--path`:
        // the library refuses an empty arch or path list, so the
        // flags must fail at parse time, not at the call.
        assert!(Cli::try_parse_from([
            "geectl",
            "remote",
            "repo-add",
            "P",
            "standard",
            "--path",
            "openSUSE:Factory/standard",
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "geectl", "remote", "repo-add", "P", "standard", "--arch", "x86_64",
        ])
        .is_err());
    }

    #[test]
    fn repo_paths_split_on_the_first_slash() {
        assert_eq!(
            parse_repo_paths(&["openSUSE:Factory/standard".to_string()]).unwrap(),
            vec![("openSUSE:Factory".to_string(), "standard".to_string())]
        );
        assert!(parse_repo_paths(&["no-slash".to_string()]).is_err());
        assert!(parse_repo_paths(&["/standard".to_string()]).is_err());
        assert!(parse_repo_paths(&["openSUSE:Factory/".to_string()]).is_err());
    }

    #[test]
    fn list_projects_renders_a_name_table() {
        let text =
            render_project_names(&["openSUSE:Factory".to_string(), "home:alice".to_string()]);
        assert!(text.contains("openSUSE:Factory"));
        assert!(text.contains("home:alice"));
        assert_eq!(render_project_names(&[]), "no projects");
    }

    #[test]
    fn diff_packages_renders_per_file_sections_verbatim() {
        let files = vec![FilePatch {
            filename: "vim.spec".to_string(),
            status: FilePatchStatus::Modified,
            diff: "--- a/vim.spec\n+++ b/vim.spec\n@@ -1 +1 @@\n-old\n+new\n".to_string(),
        }];
        let text = render_diff_packages(&files);
        assert!(text.contains("file: vim.spec (modified)"));
        assert!(text.contains("--- a/vim.spec"));
        assert_eq!(render_diff_packages(&[]), "no changes");
    }

    #[test]
    fn mutation_result_carries_dry_run_and_plan_in_order() {
        let payload = json!({ "project": "P", "repository": "standard" });
        let (payload, text) = mutation_result(
            payload,
            "project: P repository: standard".to_string(),
            "dry-run: would remove repository standard from project P".to_string(),
            true,
            Some(vec!["remove repository standard from project P".to_string()]),
        );
        assert_eq!(payload["dry_run"], true);
        assert_eq!(
            payload["plan"][0],
            "remove repository standard from project P"
        );
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "project: P repository: standard");
        assert_eq!(lines[1], "dry_run: true");
        assert!(lines[2].starts_with("dry-run: would remove"));
        assert_eq!(lines[3], "remove repository standard from project P");
    }

    #[test]
    fn list_staging_projects_parses_project_and_option_flags() {
        let command = parse(&[
            "geectl",
            "remote",
            "list-staging-projects",
            "openSUSE:Factory",
            "--no-requests",
        ]);
        assert!(matches!(
            command,
            RemoteCommand::ListStagingProjects {
                project,
                no_requests: true,
                no_status: false,
            } if project == "openSUSE:Factory"
        ));
    }

    #[test]
    fn staging_project_parses_project_name_and_option_flags() {
        let command = parse(&[
            "geectl",
            "remote",
            "staging-project",
            "openSUSE:Factory",
            "A",
            "--no-status",
        ]);
        assert!(matches!(
            command,
            RemoteCommand::StagingProject {
                project,
                name,
                no_requests: false,
                no_status: true,
            } if project == "openSUSE:Factory" && name == "A"
        ));
    }

    #[test]
    fn search_projects_by_person_parses_login_positional() {
        let command = parse(&["geectl", "remote", "search-projects-by-person", "alice"]);
        assert!(matches!(
            command,
            RemoteCommand::SearchProjectsByPerson { userid } if userid == "alice"
        ));
    }

    #[test]
    fn search_packages_by_person_parses_login_positional() {
        let command = parse(&["geectl", "remote", "search-packages-by-person", "alice"]);
        assert!(matches!(
            command,
            RemoteCommand::SearchPackagesByPerson { userid } if userid == "alice"
        ));
    }

    #[test]
    fn count_scmsync_projects_parses_url_prefix_positional() {
        let command = parse(&[
            "geectl",
            "remote",
            "count-scmsync-projects",
            "https://github.com/openSUSE/",
        ]);
        assert!(matches!(
            command,
            RemoteCommand::CountScmsyncProjects { url_prefix }
                if url_prefix == "https://github.com/openSUSE/"
        ));
    }

    #[test]
    fn list_scmsync_projects_parses_url_prefix_positional() {
        let command = parse(&[
            "geectl",
            "remote",
            "list-scmsync-projects",
            "https://github.com/openSUSE/",
        ]);
        assert!(matches!(
            command,
            RemoteCommand::ListScmsyncProjects {
                url_prefix,
                limit: None,
                offset: None,
            } if url_prefix == "https://github.com/openSUSE/"
        ));
    }

    #[test]
    fn list_scmsync_projects_parses_limit_and_offset() {
        let command = parse(&[
            "geectl",
            "remote",
            "list-scmsync-projects",
            "https://github.com/openSUSE/",
            "--limit",
            "2",
            "--offset",
            "1",
        ]);
        assert!(matches!(
            command,
            RemoteCommand::ListScmsyncProjects {
                limit: Some(2),
                offset: Some(1),
                ..
            }
        ));
    }

    #[test]
    fn list_scmsync_projects_renders_names_only() {
        // The id search carries no title, so the table is names only.
        let list = ScmsyncProjectList {
            projects: vec!["home:alice:branches:foo".to_string()],
            matches: 1,
            offset: 0,
        };
        let text = render_scmsync_projects("https://github.com/openSUSE/", &list);
        assert_eq!(text, "NAME\nhome:alice:branches:foo");
    }

    #[test]
    fn list_scmsync_projects_render_flags_a_short_page() {
        let list = ScmsyncProjectList {
            projects: vec!["home:alice:branches:foo".to_string()],
            matches: 2,
            offset: 0,
        };
        let text = render_scmsync_projects("https://github.com/openSUSE/", &list);
        assert!(text.contains("showing 1 of 2 matches"));
    }

    #[test]
    fn list_scmsync_projects_renders_an_empty_list_as_no_projects() {
        let list = ScmsyncProjectList {
            projects: vec![],
            matches: 0,
            offset: 0,
        };
        let text = render_scmsync_projects("https://github.com/openSUSE/", &list);
        assert_eq!(text, "no projects matching 'https://github.com/openSUSE/'");
    }

    #[test]
    fn list_scmsync_projects_render_flags_an_empty_page() {
        // An offset past the last match is an empty page, not no
        // matches: the total says so.
        let list = ScmsyncProjectList {
            projects: vec![],
            matches: 3,
            offset: 5,
        };
        let text = render_scmsync_projects("https://github.com/openSUSE/", &list);
        assert!(text.contains("no projects on this page"));
        assert!(text.contains("3 matches in total"));
    }

    #[test]
    fn staging_project_json_and_text_carry_state_and_requests() {
        let project = StagingProject {
            name: "openSUSE:Factory:Staging:A".to_string(),
            state: Some("acceptable".to_string()),
            staged_requests: Some(vec![StagedRequest {
                id: 123456,
                request_type: "submit".to_string(),
                creator: "alice".to_string(),
                state: "new".to_string(),
                package: Some("vim".to_string()),
                superseded_by: None,
            }]),
            untracked_requests: Some(vec![]),
            obsolete_requests: None,
        };
        let payload = staging_project_json(&project);
        assert_eq!(payload["name"], "openSUSE:Factory:Staging:A");
        assert_eq!(payload["state"], "acceptable");
        assert_eq!(payload["staged_requests"][0]["id"], 123456);
        assert_eq!(payload["untracked_requests"], json!([]));
        assert_eq!(payload["obsolete_requests"], serde_json::Value::Null);
        let text = render_staging_projects(std::slice::from_ref(&project));
        for field in [
            "openSUSE:Factory:Staging:A",
            "acceptable",
            "123456",
            "submit",
            "alice",
            "vim",
        ] {
            assert!(text.contains(field), "staging text misses {field}:\n{text}");
        }
        assert!(text.contains("untracked: none"));
        assert!(!text.contains("obsolete"));
    }

    #[test]
    fn staging_projects_renders_empty_list() {
        assert_eq!(render_staging_projects(&[]), "no staging projects");
    }

    #[test]
    fn unknown_remote_command_fails_to_parse() {
        assert!(Cli::try_parse_from(["geectl", "remote", "frobnicate"]).is_err());
        assert!(Cli::try_parse_from(["geectl", "remote", "cat", "only-one"]).is_err());
    }

    #[test]
    fn batch4_leaves_missing_positionals_fail_with_exit_code_2() {
        // Usage errors exit 2. A semantic rejection (a flag pair the
        // local merge refuses) is a runtime InvalidInput, not a
        // usage error, so it is not pinned here.
        for args in [
            vec!["geectl", "remote", "delete-link", "P"],
            vec!["geectl", "remote", "search-projects-by-person"],
            vec!["geectl", "remote", "count-scmsync-projects"],
            vec!["geectl", "build", "rebuild-package", "P"],
            vec!["geectl", "build", "restart-build", "P"],
            vec!["geectl", "build", "abort-build", "P"],
            vec!["geectl", "remote", "list-staging-projects"],
            vec!["geectl", "remote", "staging-project", "P"],
            vec!["geectl", "remote", "set-project-meta"],
            vec!["geectl", "remote", "set-package-meta", "P"],
            vec!["geectl", "remote", "update-package-meta-from-spec", "P"],
        ] {
            let err = Cli::try_parse_from(args.clone()).unwrap_err();
            assert_eq!(
                err.exit_code(),
                2,
                "args {args:?} must fail as a usage error"
            );
        }
    }

    #[test]
    fn table_aligns_columns_and_trims_trailing_space() {
        let text = render_table(
            &["NAME", "SIZE"],
            &[
                vec!["a".to_string(), "1".to_string()],
                vec!["long-name".to_string(), "22".to_string()],
            ],
        );
        assert_eq!(text, "NAME      SIZE\na         1\nlong-name 22");
    }

    #[test]
    fn table_strips_control_characters_from_cells() {
        // An escape sequence smuggled in through a server string
        // must not reach the terminal: the ESC goes, the printable
        // remainder stays.
        let text = render_table(&["NAME"], &[vec!["a\x1b[31mred".to_string()]]);
        assert_eq!(text, "NAME\na[31mred");
        assert!(!text.chars().any(|c| c.is_control() && c != '\n'));
    }

    #[test]
    fn list_scmsync_projects_render_strips_control_characters() {
        let list = ScmsyncProjectList {
            projects: vec!["home:alice\x1b[31m".to_string()],
            matches: 1,
            offset: 0,
        };
        let text = render_scmsync_projects("https://github.com/openSUSE/", &list);
        assert!(!text.chars().any(|c| c.is_control() && c != '\n'));
        assert!(text.contains("home:alice[31m"));
    }

    #[test]
    fn list_files_payload_carries_md5_but_text_does_not() {
        let listing = DirectoryListing {
            entries: vec![
                SourceFile {
                    name: "vim.spec".to_string(),
                    size: Some(1234),
                    mtime: Some(1_700_000_000),
                    md5: Some("deadbeef".to_string()),
                },
                SourceFile {
                    name: "README".to_string(),
                    size: None,
                    mtime: None,
                    md5: None,
                },
            ],
            linkinfo: None,
            serviceinfo: None,
            srcmd5: Some("0123456789abcdef0123456789abcdef".to_string()),
        };
        let payload = json!({
            "srcmd5": listing.srcmd5,
            "files": listing
                .entries
                .iter()
                .map(source_file_json)
                .collect::<Vec<_>>(),
        });
        assert_eq!(payload["srcmd5"], "0123456789abcdef0123456789abcdef");
        assert_eq!(payload["files"][0]["md5"], "deadbeef");
        assert_eq!(payload["files"][1]["md5"], Value::Null);
        let text = render_source_files(&listing.entries);
        assert!(text.contains("vim.spec"));
        assert!(text.contains("1234"));
        assert!(text.contains("1700000000"));
        assert!(text.contains("README"));
        assert!(!text.contains("deadbeef"));
        assert!(!text.contains("0123456789abcdef0123456789abcdef"));
        assert_eq!(render_source_files(&[]), "no files");
    }

    #[test]
    fn package_log_payload_carries_comment_and_srcmd5_but_text_does_not() {
        let entries = vec![HistoryEntry {
            rev: 3,
            vrev: 3,
            srcmd5: Some("abcd1234".to_string()),
            version: Some("9.1".to_string()),
            time: Some(1_700_000_000),
            user: Some("alice".to_string()),
            comment: Some("Fix a long-standing bug in the parser".to_string()),
            request_id: Some("123456".to_string()),
        }];
        let payload = json!({
            "entries": entries.iter().map(history_entry_json).collect::<Vec<_>>(),
        });
        assert_eq!(
            payload["entries"][0]["comment"],
            "Fix a long-standing bug in the parser"
        );
        assert_eq!(payload["entries"][0]["srcmd5"], "abcd1234");
        let text = render_history(&entries);
        assert!(text.contains("3"));
        assert!(text.contains("9.1"));
        assert!(text.contains("alice"));
        assert!(text.contains("123456"));
        assert!(!text.contains("abcd1234"));
        assert!(!text.contains("Fix a long-standing bug"));
        assert_eq!(render_history(&[]), "no revisions");
    }

    #[test]
    fn revision_patch_renders_per_file_sections_verbatim() {
        let patch = RevisionPatch {
            rev: 5,
            files: vec![
                FilePatch {
                    filename: "a.spec".to_string(),
                    status: FilePatchStatus::Modified,
                    diff: "--- a/a.spec\n+++ b/a.spec\n@@ -1 +1 @@\n-old\n+new\n".to_string(),
                },
                FilePatch {
                    filename: "b.txt".to_string(),
                    status: FilePatchStatus::Added,
                    diff: "--- /dev/null\n+++ b/b.txt\n@@ -0,0 +1 @@\n+hello\n".to_string(),
                },
            ],
        };
        let text = render_revision_patch(&patch);
        assert!(text.contains("file: a.spec (modified)"));
        assert!(text.contains("file: b.txt (added)"));
        assert!(text.contains("--- a/a.spec"));
        assert!(text.contains("+hello"));
        let payload = json!({
            "files": patch.files.iter().map(file_patch_json).collect::<Vec<_>>(),
        });
        assert_eq!(payload["files"][0]["status"], "modified");
        assert_eq!(payload["files"][1]["status"], "added");
        assert_eq!(
            render_revision_patch(&RevisionPatch {
                rev: 5,
                files: vec![]
            }),
            "no changes in revision 5"
        );
    }

    fn sample_project_meta() -> ProjectMeta {
        ProjectMeta {
            name: "openSUSE:Factory".to_string(),
            title: Some("Factory".to_string()),
            description: Some("The rolling distribution".to_string()),
            url: Some("https://www.opensuse.org".to_string()),
            scmsync: None,
            devel: None,
            persons: vec![NamedRole {
                name: "alice".to_string(),
                role: "maintainer".to_string(),
                email: None,
                realname: None,
            }],
            groups: vec![],
            repositories: vec![Repository {
                name: "standard".to_string(),
                arch: vec!["x86_64".to_string(), "aarch64".to_string()],
                paths: vec![("openSUSE:Factory".to_string(), "standard".to_string())],
                rebuild: None,
                block: None,
                linkedbuild: None,
                downloads: vec![],
                release_targets: vec![],
                hostsystem: vec![],
            }],
        }
    }

    #[test]
    fn project_meta_renders_every_field() {
        let meta = sample_project_meta();
        let payload = project_meta_json(&meta);
        assert_eq!(payload["name"], "openSUSE:Factory");
        assert_eq!(payload["repositories"][0]["arch"][1], "aarch64");
        let text = render_project_meta(&meta);
        assert!(text.contains("name: openSUSE:Factory"));
        assert!(text.contains("title: Factory"));
        assert!(text.contains("person alice (maintainer)"));
        assert!(text.contains("repository standard: arch x86_64, aarch64"));
        assert!(text.contains("paths openSUSE:Factory/standard"));
    }

    #[test]
    fn project_meta_text_marks_stripped_terminal_controls_in_title_and_description() {
        // Meta title and description are maintainer text and reach
        // the terminal through the meta render: escape sequences,
        // bells, and bidirectional marks are stripped, leaving a
        // marker where characters were removed, while newlines
        // survive. The parse keeps them verbatim — meta is written
        // back to the server (the setter compares the parsed
        // current meta, and branch copies the title/description to
        // the new package), so stripping at the parse would silently
        // rewrite what gets filed.
        let mut meta = sample_project_meta();
        meta.title = Some("Fa\u{1b}[2Jctory".to_string());
        meta.description = Some("The\u{7} rolling\ndistri\u{202e}bution".to_string());
        let text = render_project_meta(&meta);
        assert!(!text.contains('\u{1b}'), "text: {text}");
        assert!(!text.contains('\u{7}'), "text: {text}");
        assert!(!text.contains('\u{202e}'), "text: {text}");
        assert!(text.contains("title: Fa…[2Jctory"), "text: {text}");
        assert!(
            text.contains("description: The… rolling\ndistri…bution"),
            "text: {text}"
        );
    }

    #[test]
    fn package_meta_renders_devel_pair() {
        let meta = PackageMeta {
            name: "vim".to_string(),
            project: "openSUSE:Factory".to_string(),
            title: None,
            description: None,
            url: None,
            scmsync: None,
            releasename: Some("vim".to_string()),
            devel: Some(("editors".to_string(), "vim".to_string())),
            persons: vec![],
            groups: vec![],
            build: vec![],
        };
        let payload = package_meta_json(&meta);
        assert_eq!(payload["devel"]["project"], "editors");
        assert_eq!(payload["devel"]["package"], "vim");
        let text = render_package_meta(&meta);
        assert!(text.contains("name: vim"));
        assert!(text.contains("project: openSUSE:Factory"));
        assert!(text.contains("releasename: vim"));
        assert!(text.contains("devel: editors/vim"));
    }

    #[test]
    fn package_meta_renders_build_flags() {
        let meta = PackageMeta {
            name: "vim".to_string(),
            project: "openSUSE:Factory".to_string(),
            title: None,
            description: None,
            url: None,
            scmsync: None,
            releasename: None,
            devel: None,
            persons: vec![],
            groups: vec![],
            build: vec![
                BuildFlag {
                    enabled: false,
                    repository: Some("openSUSE_Leap_15.6".to_string()),
                    arch: None,
                },
                BuildFlag {
                    enabled: true,
                    repository: Some("openSUSE_Tumbleweed".to_string()),
                    arch: Some("x86_64".to_string()),
                },
                BuildFlag {
                    enabled: false,
                    repository: None,
                    arch: None,
                },
            ],
        };
        let payload = package_meta_json(&meta);
        assert_eq!(payload["build"][0]["enabled"], false);
        assert_eq!(payload["build"][0]["repository"], "openSUSE_Leap_15.6");
        assert!(payload["build"][0]["arch"].is_null());
        assert_eq!(payload["build"][1]["enabled"], true);
        assert_eq!(payload["build"][1]["repository"], "openSUSE_Tumbleweed");
        assert_eq!(payload["build"][1]["arch"], "x86_64");
        assert_eq!(payload["build"][2]["enabled"], false);
        assert!(payload["build"][2]["repository"].is_null());
        assert!(payload["build"][2]["arch"].is_null());
        let text = render_package_meta(&meta);
        assert!(text.contains("build: disable repository=openSUSE_Leap_15.6"));
        assert!(text.contains("build: enable repository=openSUSE_Tumbleweed arch=x86_64"));
        assert!(text.lines().any(|line| line == "build: disable"));
    }

    #[test]
    fn package_scmsync_payload_reports_a_git_backed_package() {
        let (payload, text) = package_scmsync_payload(
            "openSUSE:Factory",
            "systemd",
            Some("https://src.opensuse.org/pool/systemd#slfo-1.2"),
            None,
        )
        .unwrap();
        assert_eq!(payload["git_backed"], true);
        assert_eq!(
            payload["scmsync_url"],
            "https://src.opensuse.org/pool/systemd#slfo-1.2"
        );
        assert_eq!(payload["repo"], "pool/systemd");
        assert_eq!(payload["branch"], "slfo-1.2");
        assert!(text.contains("git_backed: true"));
        assert!(text.contains("repo: pool/systemd"));
        assert!(text.contains("branch: slfo-1.2"));
    }

    #[test]
    fn package_scmsync_payload_reports_the_tracking_branch_when_the_fragment_pins_a_commit() {
        let (payload, text) = package_scmsync_payload(
            "openSUSE:Factory",
            "systemd",
            Some(
                "https://src.opensuse.org/pool/systemd?trackingbranch=slfo-1.2#e490820bfabf010f5f267335067a52757aca72af2f62b02e38dad0d43a50f7aa",
            ),
            None,
        )
        .unwrap();
        assert_eq!(payload["git_backed"], true);
        assert_eq!(payload["repo"], "pool/systemd");
        assert_eq!(payload["branch"], "slfo-1.2");
        assert!(text.contains("branch: slfo-1.2"));
    }

    #[test]
    fn package_scmsync_payload_reports_the_tracking_branch_when_the_fragment_is_an_abbreviated_pin()
    {
        let (payload, text) = package_scmsync_payload(
            "openSUSE:Factory",
            "systemd",
            Some("https://src.opensuse.org/pool/systemd?trackingbranch=slfo-1.2#e490820"),
            None,
        )
        .unwrap();
        assert_eq!(payload["git_backed"], true);
        assert_eq!(payload["repo"], "pool/systemd");
        assert_eq!(payload["branch"], "slfo-1.2");
        assert!(text.contains("branch: slfo-1.2"));
    }

    #[test]
    fn package_scmsync_payload_prefers_the_obsinfo_tracking_branch() {
        // The real obsinfo shape: the composed URL carries only
        // `{url}#{revision}`, and the revision is a commit SHA, so
        // without the body's `trackingbranch:` line the branch
        // would read null. Live: SUSE:SLFO:1.2/systemd's obsinfo.
        let (payload, text) = package_scmsync_payload(
            "SUSE:SLFO:1.2",
            "systemd",
            Some("https://src.opensuse.org/pool/systemd#a5cf6407a4e1ca631bbb66f0b14e63b74f925f6e30cd40996ceb16a049d93dd6"),
            Some("slfo-1.2"),
        )
        .unwrap();
        assert_eq!(payload["git_backed"], true);
        assert_eq!(payload["repo"], "pool/systemd");
        assert_eq!(payload["branch"], "slfo-1.2");
        assert!(text.contains("branch: slfo-1.2"));
    }

    #[test]
    fn package_scmsync_payload_reports_an_obs_native_package_as_not_git_backed() {
        let (payload, text) =
            package_scmsync_payload("openSUSE:Factory", "vim", None, None).unwrap();
        assert_eq!(payload["git_backed"], false);
        assert!(payload["scmsync_url"].is_null());
        assert!(payload["repo"].is_null());
        assert!(payload["branch"].is_null());
        assert!(text.contains("git_backed: false"));
    }

    #[test]
    fn package_scmsync_payload_fails_closed_on_an_unparsable_url() {
        let err =
            package_scmsync_payload("openSUSE:Factory", "vim", Some("::::"), None).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
    }

    #[test]
    fn package_meta_text_marks_stripped_terminal_controls_in_title_and_description() {
        // Same rule as the project meta: strip at the render only,
        // never at the parse — the title/description round-trip to
        // the server — leaving a marker where characters were
        // removed.
        let meta = PackageMeta {
            name: "vim".to_string(),
            project: "openSUSE:Factory".to_string(),
            title: Some("Vi\u{1b}[2J IMproved".to_string()),
            description: Some("A\rvery long\u{7} description".to_string()),
            url: None,
            scmsync: None,
            releasename: None,
            devel: None,
            persons: vec![],
            groups: vec![],
            build: vec![],
        };
        let text = render_package_meta(&meta);
        assert!(!text.contains('\u{1b}'), "text: {text}");
        assert!(!text.contains('\r'), "text: {text}");
        assert!(!text.contains('\u{7}'), "text: {text}");
        assert!(text.contains("title: Vi…[2J IMproved"), "text: {text}");
        assert!(
            text.contains("description: A…very long… description"),
            "text: {text}"
        );
    }

    #[test]
    fn search_renders_titles_but_not_descriptions() {
        let packages = vec![PackageMatch {
            name: "vim".to_string(),
            project: "openSUSE:Factory".to_string(),
            title: Some("Vi IMproved".to_string()),
            description: Some("A very long description of the editor".to_string()),
        }];
        let payload = json!({
            "packages": packages.iter().map(package_match_json).collect::<Vec<_>>(),
        });
        assert_eq!(
            payload["packages"][0]["description"],
            "A very long description of the editor"
        );
        let text = render_package_matches("vim", &packages);
        assert!(text.contains("vim"));
        assert!(text.contains("openSUSE:Factory"));
        assert!(text.contains("Vi IMproved"));
        assert!(!text.contains("A very long description"));
        assert_eq!(
            render_package_matches("nothing", &[]),
            "no packages matching 'nothing'"
        );
        assert_eq!(
            render_project_matches("nothing", &[]),
            "no projects matching 'nothing'"
        );
    }

    #[test]
    fn owners_render_persons_and_groups() {
        let owners = vec![Owner {
            root_project: "openSUSE:Factory".to_string(),
            project: "openSUSE:Factory".to_string(),
            package: Some("vim".to_string()),
            persons: vec![NamedRole {
                name: "alice".to_string(),
                role: "maintainer".to_string(),
                email: Some("alice@example.com".to_string()),
                realname: Some("Alice Example".to_string()),
            }],
            groups: vec![NamedRole {
                name: "editors".to_string(),
                role: "bugowner".to_string(),
                email: None,
                realname: None,
            }],
        }];
        let payload = json!({
            "owners": owners.iter().map(owner_json).collect::<Vec<_>>(),
        });
        assert_eq!(payload["owners"][0]["package"], "vim");
        assert_eq!(
            payload["owners"][0]["persons"][0]["email"],
            "alice@example.com"
        );
        assert_eq!(
            payload["owners"][0]["persons"][0]["realname"],
            "Alice Example"
        );
        let text = render_owners(&owners, false);
        assert!(text.contains("openSUSE:Factory openSUSE:Factory vim:"));
        assert!(text.contains("persons: alice (maintainer) <alice@example.com>"));
        assert!(text.contains("groups: editors (bugowner)"));
        assert_eq!(render_owners(&[], false), "no owners");
        let verbose = render_owners(&owners, true);
        assert!(verbose.contains("persons: alice (Alice Example <alice@example.com>)"));
        assert!(verbose.contains("groups: editors (bugowner)"));
    }

    #[test]
    fn owners_render_verbose_renders_realname_and_omits_it_when_absent() {
        let owners = vec![Owner {
            root_project: "openSUSE:Factory".to_string(),
            project: "openSUSE:Factory".to_string(),
            package: Some("vim".to_string()),
            persons: vec![
                NamedRole {
                    name: "alice".to_string(),
                    role: "maintainer".to_string(),
                    email: Some("alice@example.com".to_string()),
                    realname: Some("Alice Example".to_string()),
                },
                NamedRole {
                    name: "bob".to_string(),
                    role: "bugowner".to_string(),
                    email: Some("bob@example.com".to_string()),
                    realname: None,
                },
            ],
            groups: vec![NamedRole {
                name: "editors".to_string(),
                role: "bugowner".to_string(),
                email: None,
                realname: None,
            }],
        }];
        let verbose = render_owners(&owners, true);
        assert!(
            verbose.contains(
                "persons: alice (Alice Example <alice@example.com>), bob (<bob@example.com>)"
            ),
            "verbose owners text misses the verbose persons:\n{verbose}"
        );
        assert!(verbose.contains("groups: editors (bugowner)"));
        // The default rendering is unchanged by the flag's existence.
        let text = render_owners(&owners, false);
        assert!(text.contains(
            "persons: alice (maintainer) <alice@example.com>, bob (bugowner) <bob@example.com>"
        ));
    }

    #[test]
    fn owners_render_empty_root_project_without_leading_space() {
        // The real Container response carries rootproject="": the
        // owner still renders, with no leading space before the
        // project.
        let owners = vec![Owner {
            root_project: String::new(),
            project: "openSUSE:Factory".to_string(),
            package: Some("vim".to_string()),
            persons: vec![NamedRole {
                name: "alice".to_string(),
                role: "maintainer".to_string(),
                email: None,
                realname: None,
            }],
            groups: vec![],
        }];
        let text = render_owners(&owners, false);
        assert!(text.starts_with("openSUSE:Factory vim:"));
        assert!(text.contains("persons: alice (maintainer)"));
    }

    #[test]
    fn search_text_marks_stripped_terminal_controls_in_titles() {
        // Search titles are maintainer text and reach the terminal
        // through the search tables: escape sequences, bells, and
        // bidirectional marks are stripped, leaving a marker where
        // characters were removed. Descriptions stay JSON-only and
        // are not rendered.
        let packages = vec![PackageMatch {
            name: "vim".to_string(),
            project: "openSUSE:Factory".to_string(),
            title: Some("Vi\u{1b}[2J IMproved".to_string()),
            description: Some("A very long description of the editor".to_string()),
        }];
        let text = render_package_matches("vim", &packages);
        assert!(!text.contains('\u{1b}'), "text: {text}");
        assert!(text.contains("Vi…[2J IMproved"), "text: {text}");
        assert!(!text.contains("A very long description"), "text: {text}");
        let projects = vec![ProjectMatch {
            name: "devel:languages:python".to_string(),
            title: Some("Py\u{7}thon\u{202e}".to_string()),
            description: None,
        }];
        let text = render_project_matches("python", &projects);
        assert!(!text.contains('\u{7}'), "text: {text}");
        assert!(!text.contains('\u{202e}'), "text: {text}");
        assert!(text.contains("Py…thon…"), "text: {text}");
    }

    #[test]
    fn whois_renders_realname_when_present() {
        let person = Person {
            login: "alice".to_string(),
            email: Some("alice@example.com".to_string()),
            realname: Some("Alice Example".to_string()),
            state: "confirmed".to_string(),
        };
        let text = render_person(&person);
        assert!(text.contains("login: alice"));
        assert!(text.contains("email: alice@example.com"));
        assert!(text.contains("realname: Alice Example"));
        assert!(text.contains("state: confirmed"));
        let payload = person_json(&person);
        assert_eq!(payload["login"], "alice");
        assert_eq!(payload["realname"], "Alice Example");
    }

    #[test]
    fn person_and_role_text_marks_stripped_terminal_controls() {
        // The real name and email are account-holder free text and
        // reach the terminal through the person render and role
        // lines: escape sequences, bells, and bidirectional marks
        // are stripped, leaving a marker where characters were
        // removed. The name is stripped here, not at the meta
        // parse — meta roles round-trip to the server on a role
        // grant, so stripping at the parse would silently rewrite
        // the stored name.
        let person = Person {
            login: "alice".to_string(),
            email: Some("alice\u{1b}[2J@example.com".to_string()),
            realname: Some("Al\u{7}ice\u{202e}".to_string()),
            state: "confirmed".to_string(),
        };
        let text = render_person(&person);
        assert!(!text.contains('\u{1b}'), "text: {text}");
        assert!(!text.contains('\u{7}'), "text: {text}");
        assert!(!text.contains('\u{202e}'), "text: {text}");
        assert!(
            text.contains("email: alice…[2J@example.com"),
            "text: {text}"
        );
        assert!(text.contains("realname: Al…ice…"), "text: {text}");
        let role = NamedRole {
            name: "al\u{1b}[2Jice".to_string(),
            role: "maintainer".to_string(),
            realname: None,
            email: Some("alice\u{7}@example.com".to_string()),
        };
        let text = render_named_role(&role);
        assert!(!text.contains('\u{1b}'), "text: {text}");
        assert!(!text.contains('\u{7}'), "text: {text}");
        assert_eq!(text, "al…[2Jice (maintainer) <alice…@example.com>");
    }

    #[test]
    fn project_meta_text_marks_stripped_terminal_controls_in_role_names() {
        // Meta role names reach the terminal through the meta
        // render's role lines: escape sequences, bells, and
        // bidirectional marks are stripped, leaving a marker where
        // characters were removed. The parse keeps them verbatim —
        // meta roles round-trip to the server on a role grant.
        let mut meta = sample_project_meta();
        meta.persons = vec![NamedRole {
            name: "al\u{1b}[2Jice".to_string(),
            role: "maintainer".to_string(),
            email: None,
            realname: None,
        }];
        meta.groups = vec![NamedRole {
            name: "ed\u{7}itors".to_string(),
            role: "bugowner".to_string(),
            email: None,
            realname: None,
        }];
        let text = render_project_meta(&meta);
        assert!(!text.contains('\u{1b}'), "text: {text}");
        assert!(!text.contains('\u{7}'), "text: {text}");
        assert!(
            text.contains("person al…[2Jice (maintainer)"),
            "text: {text}"
        );
        assert!(text.contains("group ed…itors (bugowner)"), "text: {text}");
    }

    #[test]
    fn owners_render_verbose_marks_stripped_terminal_controls() {
        // The verbose owner form prints the real name and email:
        // escape sequences, bells, and bidirectional marks are
        // stripped, leaving a marker where characters were removed.
        let owners = vec![Owner {
            root_project: "openSUSE:Factory".to_string(),
            project: "openSUSE:Factory".to_string(),
            package: Some("vim".to_string()),
            persons: vec![NamedRole {
                name: "alice".to_string(),
                role: "maintainer".to_string(),
                email: Some("alice\u{1b}[2J@example.com".to_string()),
                realname: Some("Al\u{7}ice\u{202e}".to_string()),
            }],
            groups: vec![],
        }];
        let text = render_owners(&owners, true);
        assert!(!text.contains('\u{1b}'), "text: {text}");
        assert!(!text.contains('\u{7}'), "text: {text}");
        assert!(!text.contains('\u{202e}'), "text: {text}");
        assert!(
            text.contains("persons: alice (Al…ice… <alice…[2J@example.com>)"),
            "text: {text}"
        );
    }

    #[test]
    fn maintainers_text_marks_stripped_terminal_controls() {
        // The maintainers table prints the name and email: escape
        // sequences, bells, and bidirectional marks are stripped,
        // leaving a marker where characters were removed.
        let maintainers = vec![NamedRole {
            name: "al\u{1b}[2Jice".to_string(),
            role: "maintainer".to_string(),
            email: Some("alice\u{7}@example.com".to_string()),
            realname: None,
        }];
        let text = render_maintainers(&maintainers);
        assert!(!text.contains('\u{1b}'), "text: {text}");
        assert!(!text.contains('\u{7}'), "text: {text}");
        assert!(text.contains("al…[2Jice"), "text: {text}");
        assert!(text.contains("alice…@example.com"), "text: {text}");
    }

    #[test]
    fn project_diff_renders_table_then_per_package_diffs() {
        let packages = vec![
            PackageDiff {
                name: "same".to_string(),
                status: PackageDiffStatus::Identical,
                files: vec![],
                requests: vec![],
            },
            PackageDiff {
                name: "vim".to_string(),
                status: PackageDiffStatus::Differs,
                files: vec![FilePatch {
                    filename: "vim.spec".to_string(),
                    status: FilePatchStatus::Modified,
                    diff: "--- a/vim.spec\n+++ b/vim.spec\n@@ -1 +1 @@\n-old\n+new\n".to_string(),
                }],
                requests: vec!["123".to_string()],
            },
            PackageDiff {
                name: "gone".to_string(),
                status: PackageDiffStatus::OnlyInOld,
                files: vec![],
                requests: vec![],
            },
        ];
        let text = render_project_diff(&packages);
        assert!(text.contains("same"));
        assert!(text.contains("identical"));
        assert!(text.contains("vim"));
        assert!(text.contains("differs"));
        assert!(text.contains("gone"));
        assert!(text.contains("only-in-old"));
        assert!(text.contains("package vim:"));
        assert!(text.contains("file: vim.spec (modified)"));
        assert!(text.contains("--- a/vim.spec"));
        assert!(text.contains("requests: 123"));
        let payload = json!({
            "packages": packages.iter().map(package_diff_json).collect::<Vec<_>>(),
        });
        assert_eq!(payload["packages"][1]["status"], "differs");
        assert_eq!(payload["packages"][1]["requests"][0], "123");
        assert_eq!(render_project_diff(&[]), "no packages");
    }

    #[test]
    fn link_target_result_carries_target_in_both_formats() {
        let (payload, text) = link_target_result(
            "openSUSE:Factory",
            "vim",
            &Some(("editors".to_string(), "vim".to_string())),
        );
        assert_eq!(payload["target"]["project"], "editors");
        assert_eq!(payload["target"]["package"], "vim");
        assert_eq!(
            text,
            "project: openSUSE:Factory package: vim\nlink: editors/vim"
        );
        let (payload, text) = link_target_result("openSUSE:Factory", "vim", &None);
        assert_eq!(payload["target"], Value::Null);
        assert_eq!(text, "project: openSUSE:Factory package: vim\nno link");
    }

    #[test]
    fn expand_link_result_carries_merged_files_in_both_formats() {
        let expanded = ExpandedLink {
            files: vec![
                SourceFile {
                    name: "foo.spec".to_string(),
                    size: None,
                    mtime: None,
                    md5: Some("11111111111111111111111111111111".to_string()),
                },
                SourceFile {
                    name: "newfile".to_string(),
                    size: None,
                    mtime: None,
                    md5: Some("77777777777777777777777777777777".to_string()),
                },
            ],
            target: Some(("openSUSE:Factory".to_string(), "foo".to_string())),
            baserev: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
            branch: true,
        };
        let (payload, text) = expand_link_result("home:alice", "foo", None, &expanded);
        assert_eq!(payload["target"]["project"], "openSUSE:Factory");
        assert_eq!(payload["target"]["package"], "foo");
        assert_eq!(payload["baserev"], "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        assert_eq!(payload["branch"], true);
        assert_eq!(payload["files"][0]["name"], "foo.spec");
        assert_eq!(
            payload["files"][0]["md5"],
            "11111111111111111111111111111111"
        );
        assert_eq!(payload["files"][1]["name"], "newfile");
        assert!(text.contains(
            "link: openSUSE:Factory/foo baserev: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa (branch)"
        ));
        assert!(text.contains("foo.spec"));
        assert!(text.contains("newfile"));
        let plain = ExpandedLink {
            files: vec![],
            target: None,
            baserev: None,
            branch: false,
        };
        let (payload, text) = expand_link_result("openSUSE:Factory", "foo", None, &plain);
        assert_eq!(payload["target"], Value::Null);
        assert_eq!(payload["branch"], false);
        assert!(text.contains("no link"));
        assert!(text.contains("no files"));
    }

    #[test]
    fn cat_result_is_verbatim_with_rev_null_or_some() {
        let (payload, text) = cat_result(
            "openSUSE:Factory",
            "vim",
            "vim.spec",
            None,
            "Name: vim\n".to_string(),
        );
        assert_eq!(payload["rev"], Value::Null);
        assert_eq!(payload["content"], "Name: vim\n");
        assert_eq!(text, "Name: vim\n");
        let (payload, text) = cat_result(
            "openSUSE:Factory",
            "vim",
            "vim.spec",
            Some(RevisionSpec::Rev(12)),
            "Name: vim\n".to_string(),
        );
        assert_eq!(payload["rev"], 12);
        assert_eq!(text, "Name: vim\n");
        let (payload, text) = cat_result(
            "openSUSE:Factory",
            "vim",
            "vim.spec",
            Some(RevisionSpec::Md5(
                "0123456789abcdef0123456789abcdef".to_string(),
            )),
            "Name: vim\n".to_string(),
        );
        assert_eq!(payload["rev"], "0123456789abcdef0123456789abcdef");
        assert_eq!(text, "Name: vim\n");
        // The `Sha` arm exists for match exhaustiveness only: the
        // client refuses a SHA before the result renders, so a live
        // `cat` never carries one.
        let (payload, text) = cat_result(
            "openSUSE:Factory",
            "vim",
            "vim.spec",
            Some(RevisionSpec::Sha(
                "0123456789abcdef0123456789abcdef01234567".to_string(),
            )),
            "Name: vim\n".to_string(),
        );
        assert_eq!(payload["rev"], "0123456789abcdef0123456789abcdef01234567");
        assert_eq!(text, "Name: vim\n");
    }

    #[test]
    fn download_result_carries_path_size_and_rev() {
        // The expected path strings come from the path's display:
        // a `/tmp/...` literal renders with backslashes on Windows.
        let path = Path::new("/tmp/vim-9.1.tar.gz");
        let (payload, text) =
            download_result("openSUSE:Factory", "vim", "vim-9.1.tar.gz", None, path, 6);
        assert_eq!(payload["project"], "openSUSE:Factory");
        assert_eq!(payload["package"], "vim");
        assert_eq!(payload["file"], "vim-9.1.tar.gz");
        assert_eq!(payload["rev"], Value::Null);
        assert_eq!(
            payload["path"].as_str().unwrap(),
            path.to_string_lossy().as_ref()
        );
        assert_eq!(payload["size_bytes"], 6);
        assert_eq!(
            text,
            format!(
                "project: openSUSE:Factory package: vim file: vim-9.1.tar.gz\ndownloaded vim-9.1.tar.gz (6 bytes) to {}",
                path.display()
            )
        );
        let (payload, text) = download_result(
            "openSUSE:Factory",
            "vim",
            "vim-9.1.tar.gz",
            Some(&RevisionSpec::Rev(2)),
            path,
            6,
        );
        assert_eq!(payload["rev"], "2");
        assert!(text.contains("downloaded vim-9.1.tar.gz (6 bytes)"));
        let md5 = RevisionSpec::parse("AABBCCDDAABBCCDDAABBCCDDAABBCCDD").unwrap();
        let (payload, _) = download_result(
            "openSUSE:Factory",
            "vim",
            "vim-9.1.tar.gz",
            Some(&md5),
            path,
            6,
        );
        assert_eq!(payload["rev"], "aabbccddaabbccddaabbccddaabbccdd");
    }

    #[test]
    fn list_packages_result_renders_table_or_empty_line() {
        let (payload, text) = list_packages_result(
            "openSUSE:Factory",
            vec!["curl".to_string(), "vim".to_string()],
        );
        assert_eq!(payload["project"], "openSUSE:Factory");
        assert_eq!(payload["packages"][0], "curl");
        assert_eq!(payload["packages"][1], "vim");
        assert_eq!(text, "project: openSUSE:Factory\nNAME\ncurl\nvim");
        let (payload, text) = list_packages_result("openSUSE:Factory", vec![]);
        assert_eq!(payload["packages"], json!([]));
        assert_eq!(text, "project: openSUSE:Factory\nno packages");
    }

    #[test]
    fn devel_packages_result_renders_table_or_empty_line() {
        let (payload, text) =
            devel_packages_result("devel:languages:python", vec!["foo".to_string()]);
        assert_eq!(payload["devel_project"], "devel:languages:python");
        assert_eq!(payload["packages"][0], "foo");
        assert_eq!(text, "devel-project: devel:languages:python\nNAME\nfoo");
        let (payload, text) = devel_packages_result("devel:languages:python", vec![]);
        assert_eq!(payload["packages"], json!([]));
        assert_eq!(text, "devel-project: devel:languages:python\nno packages");
    }

    #[test]
    fn maintainers_result_renders_table_or_empty_line() {
        let (payload, text) = maintainers_result(
            "openSUSE:Factory",
            "vim",
            vec![NamedRole {
                name: "alice".to_string(),
                role: "maintainer".to_string(),
                email: Some("alice@example.com".to_string()),
                realname: None,
            }],
        );
        assert_eq!(payload["maintainers"][0]["name"], "alice");
        assert_eq!(payload["maintainers"][0]["role"], "maintainer");
        assert_eq!(payload["maintainers"][0]["email"], "alice@example.com");
        assert!(text.contains("NAME"));
        assert!(text.contains("alice"));
        assert!(text.contains("maintainer"));
        assert!(text.contains("EMAIL"));
        assert!(text.contains("alice@example.com"));
        let (payload, text) = maintainers_result("openSUSE:Factory", "vim", vec![]);
        assert_eq!(payload["maintainers"], json!([]));
        assert_eq!(
            text,
            "project: openSUSE:Factory package: vim\nno maintainers"
        );
    }

    #[test]
    fn obs_maintainers_with_scope_flags_the_project_fallback() {
        let owners = vec![
            Owner {
                root_project: "openSUSE:Factory".to_string(),
                project: "devel:languages:perl".to_string(),
                package: Some("perl-Mojolicious".to_string()),
                persons: vec![
                    NamedRole {
                        name: "alice".to_string(),
                        role: "maintainer".to_string(),
                        email: Some("alice@example.com".to_string()),
                        realname: None,
                    },
                    NamedRole {
                        name: "bob".to_string(),
                        role: "bugowner".to_string(),
                        email: Some("bob@example.com".to_string()),
                        realname: None,
                    },
                ],
                groups: vec![],
            },
            Owner {
                root_project: "openSUSE:Factory".to_string(),
                project: "openSUSE:Factory".to_string(),
                package: None,
                persons: vec![NamedRole {
                    name: "carol".to_string(),
                    role: "maintainer".to_string(),
                    email: None,
                    realname: None,
                }],
                groups: vec![NamedRole {
                    name: "factory-maintainers".to_string(),
                    role: "maintainer".to_string(),
                    email: None,
                    realname: None,
                }],
            },
        ];
        let rows = obs_maintainers_with_scope(&owners, "perl-Mojolicious");
        assert_eq!(
            rows,
            vec![
                (
                    "alice".to_string(),
                    ObsMaintainerScope::Package,
                    Some("alice@example.com".to_string())
                ),
                ("carol".to_string(), ObsMaintainerScope::Project, None),
                (
                    "factory-maintainers".to_string(),
                    ObsMaintainerScope::Project,
                    None
                ),
            ]
        );
    }

    #[test]
    fn union_maintainers_merges_both_indexes() {
        let merged = union_maintainers(
            vec![
                (
                    "bob".to_string(),
                    ObsMaintainerScope::Package,
                    Some("bob@example.com".to_string()),
                ),
                ("carol".to_string(), ObsMaintainerScope::Project, None),
            ],
            vec![
                "alice".to_string(),
                "bob".to_string(),
                "@pkg-group".to_string(),
            ],
        );
        assert_eq!(
            merged
                .iter()
                .map(|row| row.name.as_str())
                .collect::<Vec<_>>(),
            vec!["@pkg-group", "alice", "bob", "carol"]
        );
        let bob = &merged[2];
        assert_eq!(bob.sources, vec!["obs", "git"]);
        assert_eq!(bob.obs_scope, Some(ObsMaintainerScope::Package));
        assert_eq!(bob.email.as_deref(), Some("bob@example.com"));
        let alice = &merged[1];
        assert_eq!(alice.sources, vec!["git"]);
        assert_eq!(alice.obs_scope, None);
        assert_eq!(alice.email, None);
        let carol = &merged[3];
        assert_eq!(carol.sources, vec!["obs"]);
        assert_eq!(carol.obs_scope, Some(ObsMaintainerScope::Project));
    }

    #[test]
    fn maintainership_repo_url_prefers_the_project_repo() {
        // The live perl shape: the package repo and the project repo.
        let body = "mtime: 1794059301\ncommit: abc\nurl: https://src.opensuse.org/perl/perl-Mojolicious\nrevision: abc\nprojectscmsync: https://src.opensuse.org/perl/_ObsPrj\n";
        assert_eq!(
            maintainership_repo_url(Some((
                "https://src.opensuse.org/perl/perl-Mojolicious#abc".to_string(),
                Some(body.to_string())
            ))),
            Some("https://src.opensuse.org/perl/_ObsPrj".to_string())
        );
        // No project repo: the package repo itself.
        let body = "mtime: 1\nurl: https://src.opensuse.org/xmpp/libstrophe\nrevision: abc\n";
        assert_eq!(
            maintainership_repo_url(Some((
                "https://src.opensuse.org/xmpp/libstrophe#abc".to_string(),
                Some(body.to_string())
            ))),
            Some("https://src.opensuse.org/xmpp/libstrophe#abc".to_string())
        );
        // A URL from the meta carries no obsinfo body, so there is
        // no project repo to prefer.
        assert_eq!(
            maintainership_repo_url(Some((
                "https://src.opensuse.org/xmpp/libstrophe#abc".to_string(),
                None
            ))),
            Some("https://src.opensuse.org/xmpp/libstrophe#abc".to_string())
        );
        assert_eq!(maintainership_repo_url(None), None);
    }

    #[test]
    fn union_maintainers_package_scope_wins_over_project() {
        let merged = union_maintainers(
            vec![
                ("alice".to_string(), ObsMaintainerScope::Project, None),
                (
                    "alice".to_string(),
                    ObsMaintainerScope::Package,
                    Some("alice@example.com".to_string()),
                ),
            ],
            vec![],
        );
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].obs_scope, Some(ObsMaintainerScope::Package));
        assert_eq!(merged[0].email.as_deref(), Some("alice@example.com"));
    }

    #[test]
    fn union_maintainers_matches_names_case_insensitively() {
        // An OBS/Gitea login case divergence is one person, not
        // two rows: the first-seen spelling wins, and the row
        // carries both sources and the OBS email.
        let merged = union_maintainers(
            vec![
                (
                    "Alice".to_string(),
                    ObsMaintainerScope::Package,
                    Some("alice@example.com".to_string()),
                ),
                ("bob".to_string(), ObsMaintainerScope::Project, None),
            ],
            vec!["alice".to_string(), "BOB".to_string()],
        );
        assert_eq!(merged.len(), 2);
        let alice = &merged[0];
        assert_eq!(alice.name, "Alice");
        assert_eq!(alice.sources, vec!["obs", "git"]);
        assert_eq!(alice.obs_scope, Some(ObsMaintainerScope::Package));
        assert_eq!(alice.email.as_deref(), Some("alice@example.com"));
        let bob = &merged[1];
        assert_eq!(bob.name, "bob");
        assert_eq!(bob.sources, vec!["obs", "git"]);
        assert_eq!(bob.obs_scope, Some(ObsMaintainerScope::Project));
        // The same divergence inside the OBS index alone.
        let merged = union_maintainers(
            vec![
                ("Alice".to_string(), ObsMaintainerScope::Project, None),
                (
                    "alice".to_string(),
                    ObsMaintainerScope::Package,
                    Some("alice@example.com".to_string()),
                ),
            ],
            vec![],
        );
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].name, "Alice");
        assert_eq!(merged[0].obs_scope, Some(ObsMaintainerScope::Package));
        assert_eq!(merged[0].email.as_deref(), Some("alice@example.com"));
    }

    #[test]
    fn git_maintainers_for_package_maps_not_found_to_status() {
        // The --instance path resolves the alias's own token
        // variables; the lock and the restores keep those
        // process-wide variables inside this test. Both set is a
        // configuration error, so the file variable is removed
        // alongside the token set.
        let _lock = GITEA_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _token = RestoreVar::set("GEECTL_GITEA_TOKEN_TEST", "test-token");
        let _token_file = RestoreVar::remove("GEECTL_GITEA_TOKEN_FILE_TEST");
        let debug = Debug::new(false, false);
        let instances = vec![("test".to_string(), "https://src.opensuse.org".to_string())];
        let scmsync = Some((
            "https://src.opensuse.org/pool/systemd#abc".to_string(),
            None,
        ));
        let url = "https://src.opensuse.org/api/v1/repos/pool/systemd/raw/_maintainership.json";
        // No file at all: the read 404s.
        let http = FakeHttp::new().with_get_error(url, ErrorKind::NotFound);
        let git = git_maintainers_for_package(
            &http,
            &debug,
            Some("test"),
            &instances,
            "systemd",
            scmsync.clone(),
        )
        .unwrap();
        assert_eq!(git.repo.as_deref(), Some("pool/systemd"));
        assert_eq!(git.status, "no-file");
        assert!(git.names.is_empty());
        // A file without an entry for the package.
        let http = FakeHttp::new().with_get(
            url,
            r#"{"header": {"document": "obs-maintainers", "version": "1.0"}, "project": {"users": ["project_owner1"], "groups": []}, "packages": {"other": {"users": ["alice"], "groups": []}}}"#,
        );
        let git = git_maintainers_for_package(
            &http,
            &debug,
            Some("test"),
            &instances,
            "systemd",
            scmsync,
        )
        .unwrap();
        assert_eq!(git.repo.as_deref(), Some("pool/systemd"));
        assert_eq!(git.status, "no-entry");
        assert!(git.names.is_empty());
        // No scmsync at all: no git side.
        let git =
            git_maintainers_for_package(&http, &debug, Some("test"), &instances, "systemd", None)
                .unwrap();
        assert_eq!(git.repo, None);
        assert_eq!(git.status, "no-scmsync");
        assert!(git.names.is_empty());
    }

    #[test]
    fn gitea_client_for_scmsync_uses_the_configured_instance_token_without_flags() {
        // The no-flag path resolves the token for the host the
        // scmsync URL names: the alias matching that host wins
        // over the plain variables, and the client is built for
        // that host. The fake home keeps the developer's real
        // config out of the read; both locks serialize the
        // process-wide variables this path reads.
        let _home_lock = HOME_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _gitea_lock = GITEA_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = TestTempDir::new("scmsync-noflag");
        let xdg = home.0.join("xdg");
        let _home = RestoreVar::set("HOME", home.0.to_str().unwrap());
        let _xdg = RestoreVar::set("XDG_CONFIG_HOME", xdg.to_str().unwrap());
        let _url = RestoreVar::remove(config::GITEA_URL_VAR);
        let _token = RestoreVar::set(GITEA_TOKEN_VAR, "plain-token");
        let _token_file = RestoreVar::remove(GITEA_TOKEN_FILE_VAR);
        let _alias_token = RestoreVar::set("GEECTL_GITEA_TOKEN_TEST", "alias-token");
        let _alias_token_file = RestoreVar::remove("GEECTL_GITEA_TOKEN_FILE_TEST");
        let debug = Debug::new(false, false);
        let instances = vec![("test".to_string(), "https://src.opensuse.org".to_string())];
        let http = FakeHttp::new().with_get(
            "https://src.opensuse.org/api/v1/repos/pool/systemd",
            r#"{"owner": {"login": "pool"}, "name": "systemd", "full_name": "pool/systemd", "default_branch": "factory", "private": false, "clone_url": "https://src.opensuse.org/pool/systemd.git", "ssh_url": "gitea@src.opensuse.org:pool/systemd.git"}"#,
        );
        let (client, parsed) = gitea_client_for_scmsync(
            &http,
            &debug,
            "https://src.opensuse.org/pool/systemd#abc",
            None,
            &instances,
        )
        .unwrap();
        assert_eq!(client.base_url(), "https://src.opensuse.org");
        assert_eq!(parsed.owner, "pool");
        assert_eq!(parsed.repo, "systemd");
        assert!(client.has_auth());
        let repo = client.repo_get("pool", "systemd").unwrap();
        assert_eq!(repo.full_name, "pool/systemd");
        // The recorded bearer proves the alias token — the
        // configured instance's token for this host — went to
        // the request, not the plain token.
        assert_eq!(
            http.get_bearer_tokens(),
            vec![(
                "https://src.opensuse.org/api/v1/repos/pool/systemd".to_string(),
                Some("alias-token".to_string())
            )]
        );
    }

    #[test]
    fn gitea_client_for_scmsync_rejects_a_malformed_source() {
        // A malformed scmsync source stays an error at this seam:
        // the parse refuses it before any token is resolved or
        // any request is sent.
        let http = FakeHttp::new();
        let debug = Debug::new(false, false);
        let instances: Vec<(String, String)> = vec![];
        for source in [
            "not-a-scmsync-url",
            "https://src.opensuse.org/only-an-owner",
        ] {
            match gitea_client_for_scmsync(&http, &debug, source, None, &instances) {
                Ok(_) => panic!("a malformed scmsync source must fail: {source}"),
                Err(err) => {
                    assert_eq!(err.kind(), ErrorKind::InvalidInput);
                    assert!(err.context.contains(source));
                }
            }
        }
    }

    #[test]
    fn maintainers_union_result_carries_git_status_and_sources() {
        let merged = union_maintainers(
            vec![(
                "bob".to_string(),
                ObsMaintainerScope::Package,
                Some("bob@example.com".to_string()),
            )],
            vec!["alice".to_string(), "bob".to_string()],
        );
        let (payload, text) = maintainers_union_result(
            "devel:languages:perl",
            "perl-Mojolicious",
            Some("perl/_ObsPrj"),
            "ok",
            merged,
        );
        assert_eq!(payload["git_repo"], "perl/_ObsPrj");
        assert_eq!(payload["git_status"], "ok");
        assert_eq!(payload["maintainers"][0]["name"], "alice");
        assert_eq!(payload["maintainers"][0]["sources"], json!(["git"]));
        assert_eq!(payload["maintainers"][0]["obs_scope"], Value::Null);
        assert_eq!(payload["maintainers"][0]["email"], Value::Null);
        assert_eq!(payload["maintainers"][1]["name"], "bob");
        assert_eq!(payload["maintainers"][1]["sources"], json!(["obs", "git"]));
        assert_eq!(payload["maintainers"][1]["obs_scope"], "package");
        assert_eq!(payload["maintainers"][1]["email"], "bob@example.com");
        assert!(text.contains("git: perl/_ObsPrj"));
        assert!(text.contains("alice"));
        assert!(text.contains("bob"));
        assert!(text.contains("obs, git"));
        assert!(text.contains("bob@example.com"));
        let (payload, text) =
            maintainers_union_result("openSUSE:Factory", "vim", None, "no-scmsync", vec![]);
        assert_eq!(payload["git_repo"], Value::Null);
        assert_eq!(payload["git_status"], "no-scmsync");
        assert_eq!(payload["maintainers"], json!([]));
        assert_eq!(
            text,
            "project: openSUSE:Factory package: vim\ngit: none\nno maintainers"
        );
        let (_, text) = maintainers_union_result(
            "openSUSE:Factory",
            "vim",
            Some("pool/vim"),
            "no-entry",
            vec![],
        );
        assert!(text.contains("git: pool/vim (no entry for vim)"));
        let (_, text) = maintainers_union_result(
            "openSUSE:Factory",
            "vim",
            Some("pool/vim"),
            "no-file",
            vec![],
        );
        assert!(text.contains("git: pool/vim (no _maintainership.json)"));
    }

    #[test]
    fn devel_project_result_carries_pair_or_none_line() {
        let (payload, text) = devel_project_result(
            "openSUSE:Factory",
            "vim",
            Some(("editors".to_string(), "vim".to_string())),
        );
        assert_eq!(payload["project"], "openSUSE:Factory");
        assert_eq!(payload["package"], "vim");
        assert_eq!(payload["devel_project"], "editors");
        assert_eq!(payload["devel_package"], "vim");
        assert_eq!(
            text,
            "project: openSUSE:Factory package: vim\ndevel project: editors package: vim"
        );
        let (payload, text) = devel_project_result("openSUSE:Factory", "vim", None);
        assert_eq!(payload["project"], "openSUSE:Factory");
        assert_eq!(payload["devel_project"], Value::Null);
        assert_eq!(payload["devel_package"], Value::Null);
        assert_eq!(
            text,
            "project: openSUSE:Factory package: vim\nno devel project"
        );
        // A non-Factory target is the query coordinate, not the
        // answer: the header carries it so two runs cannot be
        // confused in text mode.
        let (_, text) = devel_project_result(
            "test:factory",
            "vim",
            Some(("test:devel".to_string(), "vim".to_string())),
        );
        assert_eq!(
            text,
            "project: test:factory package: vim\ndevel project: test:devel package: vim"
        );
    }

    #[test]
    fn versions_result_carries_a_row_per_product() {
        let (payload, text) = versions_result(
            "vim",
            vec![
                ProductVersion {
                    product: "openSUSE:Factory".to_string(),
                    version: Some("9.1".to_string()),
                },
                ProductVersion {
                    product: "openSUSE:Leap:16.0".to_string(),
                    version: None,
                },
            ],
        );
        assert_eq!(payload["package"], "vim");
        assert_eq!(payload["versions"][0]["product"], "openSUSE:Factory");
        assert_eq!(payload["versions"][0]["version"], "9.1");
        assert_eq!(payload["versions"][1]["product"], "openSUSE:Leap:16.0");
        assert_eq!(payload["versions"][1]["version"], Value::Null);
        assert_eq!(
            text,
            "package: vim\nproduct            version\nopenSUSE:Factory   9.1\nopenSUSE:Leap:16.0 -"
        );
    }

    #[test]
    fn versions_result_strips_bidi_marks_from_a_canned_spec_version() {
        // A crafted `Version:` line carrying bidi/mark characters
        // must not survive into the table: the strip at the render
        // leaves its marker where the run was removed. The payload
        // keeps the version raw, like the other builders.
        let version = parse_spec_version("Name: foo\nVersion: 1.0\u{202e}2.0\nRelease: 1\n");
        let (payload, text) = versions_result(
            "foo",
            vec![ProductVersion {
                product: "openSUSE:Factory".to_string(),
                version,
            }],
        );
        assert_eq!(
            payload["versions"][0]["version"].as_str(),
            Some("1.0\u{202e}2.0")
        );
        assert!(text.contains("1.0\u{2026}2.0"));
        assert!(!text.contains('\u{202e}'));
    }

    #[test]
    fn apply_exact_keeps_only_exact_names() {
        let packages = vec![
            PackageMatch {
                name: "vim".to_string(),
                project: "openSUSE:Factory".to_string(),
                title: None,
                description: None,
            },
            PackageMatch {
                name: "vim-data".to_string(),
                project: "openSUSE:Factory".to_string(),
                title: None,
                description: None,
            },
        ];
        let kept = apply_exact(packages.clone(), "vim", false, |m| m.name.as_str());
        assert_eq!(kept.len(), 2);
        let kept = apply_exact(packages, "vim", true, |m| m.name.as_str());
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].name, "vim");
        let projects = vec![ProjectMatch {
            name: "openSUSE:Factory".to_string(),
            title: None,
            description: None,
        }];
        let kept = apply_exact(projects, "openSUSE", true, |m| m.name.as_str());
        assert!(kept.is_empty());
    }

    #[test]
    fn search_projects_renders_non_empty_table() {
        let matches = vec![ProjectMatch {
            name: "openSUSE:Factory".to_string(),
            title: Some("Factory".to_string()),
            description: Some("A very long description".to_string()),
        }];
        let text = render_project_matches("openSUSE", &matches);
        assert!(text.contains("openSUSE:Factory"));
        assert!(text.contains("Factory"));
        assert!(!text.contains("A very long description"));
    }

    #[test]
    fn whois_renders_without_realname() {
        let person = Person {
            login: "alice".to_string(),
            email: Some("alice@example.com".to_string()),
            realname: None,
            state: "confirmed".to_string(),
        };
        let text = render_person(&person);
        assert!(text.contains("login: alice"));
        assert!(text.contains("email: alice@example.com"));
        assert!(!text.contains("realname:"));
        assert!(text.contains("state: confirmed"));
        assert_eq!(person_json(&person)["realname"], Value::Null);
    }

    #[test]
    fn owners_render_package_none_as_dash() {
        let owners = vec![Owner {
            root_project: "openSUSE:Factory".to_string(),
            project: "openSUSE:Factory".to_string(),
            package: None,
            persons: vec![],
            groups: vec![],
        }];
        let payload = json!({
            "owners": owners.iter().map(owner_json).collect::<Vec<_>>(),
        });
        assert_eq!(payload["owners"][0]["package"], Value::Null);
        let text = render_owners(&owners, false);
        assert!(text.contains("openSUSE:Factory openSUSE:Factory -:"));
        assert!(text.contains("persons: -"));
        assert!(text.contains("groups: -"));
    }

    #[test]
    fn revision_patch_rev_one_has_no_previous_revision() {
        assert_eq!(
            render_revision_patch(&RevisionPatch {
                rev: 1,
                files: vec![]
            }),
            "revision 1 has no previous revision to diff against"
        );
        assert_eq!(
            render_revision_patch(&RevisionPatch {
                rev: 5,
                files: vec![]
            }),
            "no changes in revision 5"
        );
    }

    #[test]
    fn repo_add_result_line_carries_arch_and_paths() {
        let arch = vec!["x86_64".to_string(), "aarch64".to_string()];
        let paths = vec![("openSUSE:Factory".to_string(), "standard".to_string())];
        assert_eq!(
            repo_add_result_line("standard", "P", &arch, &paths, false, true),
            "dry-run: would add repository standard to project P (arch: x86_64, aarch64; paths: openSUSE:Factory/standard)"
        );
        assert_eq!(
            repo_add_result_line("standard", "P", &arch, &paths, false, false),
            "added repository standard to project P (arch: x86_64, aarch64; paths: openSUSE:Factory/standard)"
        );
    }

    #[test]
    fn repo_add_result_line_marks_publish_disabled_on_live_line_only() {
        let arch = vec!["x86_64".to_string()];
        let paths = vec![("openSUSE:Factory".to_string(), "standard".to_string())];
        assert_eq!(
            repo_add_result_line("standard", "P", &arch, &paths, true, false),
            "added repository standard to project P (arch: x86_64; paths: openSUSE:Factory/standard) (publish disabled)"
        );
        // The dry-run result line carries no suffix: the plan names it.
        assert_eq!(
            repo_add_result_line("standard", "P", &arch, &paths, true, true),
            "dry-run: would add repository standard to project P (arch: x86_64; paths: openSUSE:Factory/standard)"
        );
    }

    #[test]
    fn repo_add_result_line_omits_empty_segments() {
        let no_arch: Vec<String> = Vec::new();
        let paths = vec![("openSUSE:Factory".to_string(), "standard".to_string())];
        assert_eq!(
            repo_add_result_line("standard", "P", &no_arch, &paths, false, false),
            "added repository standard to project P (paths: openSUSE:Factory/standard)"
        );
        let arch = vec!["x86_64".to_string()];
        let no_paths: Vec<(String, String)> = Vec::new();
        assert_eq!(
            repo_add_result_line("standard", "P", &arch, &no_paths, false, false),
            "added repository standard to project P (arch: x86_64)"
        );
        assert_eq!(
            repo_add_result_line("standard", "P", &no_arch, &no_paths, false, false),
            "added repository standard to project P"
        );
        assert_eq!(
            repo_add_result_line("standard", "P", &no_arch, &no_paths, true, false),
            "added repository standard to project P (publish disabled)"
        );
    }

    /// The design doc's worked example for `list-files`, pinned
    /// literally: the `NAME SIZE MTIME` table under the coordinate
    /// header, `-` for an unknown size or mtime.
    #[test]
    fn list_files_text_is_the_design_table() {
        let files = vec![
            SourceFile {
                name: "vim.spec".to_string(),
                size: Some(1234),
                mtime: Some(1_700_000_000),
                md5: Some("deadbeef".to_string()),
            },
            SourceFile {
                name: "README".to_string(),
                size: None,
                mtime: None,
                md5: None,
            },
        ];
        let text = with_header(
            "project: openSUSE:Factory package: vim",
            render_source_files(&files),
        );
        assert_eq!(
            text,
            "project: openSUSE:Factory package: vim\nNAME     SIZE MTIME\nvim.spec 1234 1700000000\nREADME   -    -"
        );
    }

    #[test]
    fn package_log_text_is_a_table() {
        let entries = vec![HistoryEntry {
            rev: 3,
            vrev: 3,
            srcmd5: Some("abcd1234".to_string()),
            version: Some("9.1".to_string()),
            time: Some(1_700_000_000),
            user: Some("alice".to_string()),
            comment: Some("Fix a long-standing bug in the parser".to_string()),
            request_id: Some("123456".to_string()),
        }];
        let text = with_header(
            "project: openSUSE:Factory package: vim",
            render_history(&entries),
        );
        let mut lines = text.lines();
        assert_eq!(
            lines.next().unwrap(),
            "project: openSUSE:Factory package: vim"
        );
        assert_eq!(
            lines.next().unwrap(),
            "REV VREV VERSION TIME       USER  REQUEST"
        );
        assert_eq!(
            lines.next().unwrap(),
            "3   3    9.1     1700000000 alice 123456"
        );
        assert!(lines.next().is_none());
    }

    /// The agreement test: every id, name, and revision the JSON
    /// payload carries appears in the text rendering, except the
    /// documented omissions (md5, srcmd5, comments; descriptions
    /// only in search tables).
    #[test]
    fn text_carries_every_identifying_field() {
        let meta = sample_project_meta();
        let payload = project_meta_json(&meta);
        let text = render_project_meta(&meta);
        for field in [
            "openSUSE:Factory",
            "Factory",
            "The rolling distribution",
            "url: https://www.opensuse.org",
            "alice",
            "maintainer",
            "standard",
            "x86_64",
            "aarch64",
        ] {
            assert!(
                text.contains(field),
                "project meta text misses {field}:\n{text}"
            );
        }
        assert_eq!(payload["repositories"][0]["name"], "standard");

        let package_meta = PackageMeta {
            name: "vim".to_string(),
            project: "openSUSE:Factory".to_string(),
            title: Some("Vi IMproved".to_string()),
            description: Some("A very long description".to_string()),
            url: Some("https://www.vim.org".to_string()),
            scmsync: None,
            releasename: Some("vim".to_string()),
            devel: Some(("editors".to_string(), "vim".to_string())),
            persons: vec![NamedRole {
                name: "alice".to_string(),
                role: "maintainer".to_string(),
                email: None,
                realname: None,
            }],
            groups: vec![],
            build: vec![],
        };
        let text = render_package_meta(&package_meta);
        for field in [
            "vim",
            "openSUSE:Factory",
            "Vi IMproved",
            "A very long description",
            "https://www.vim.org",
            "editors/vim",
            "alice (maintainer)",
        ] {
            assert!(
                text.contains(field),
                "package meta text misses {field}:\n{text}"
            );
        }

        let owners = vec![Owner {
            root_project: "openSUSE:Factory".to_string(),
            project: "openSUSE:Factory".to_string(),
            package: Some("vim".to_string()),
            persons: vec![NamedRole {
                name: "alice".to_string(),
                role: "maintainer".to_string(),
                email: None,
                realname: None,
            }],
            groups: vec![NamedRole {
                name: "editors".to_string(),
                role: "bugowner".to_string(),
                email: None,
                realname: None,
            }],
        }];
        let text = render_owners(&owners, false);
        for field in [
            "openSUSE:Factory",
            "vim",
            "alice (maintainer)",
            "editors (bugowner)",
        ] {
            assert!(text.contains(field), "owners text misses {field}:\n{text}");
        }
        assert_eq!(owner_json(&owners[0])["package"], "vim");

        let matches = vec![PackageMatch {
            name: "vim".to_string(),
            project: "openSUSE:Factory".to_string(),
            title: Some("Vi IMproved".to_string()),
            description: Some("A very long description".to_string()),
        }];
        let text = render_package_matches("vim", &matches);
        for field in ["vim", "openSUSE:Factory", "Vi IMproved"] {
            assert!(text.contains(field), "search text misses {field}:\n{text}");
        }
        assert!(!text.contains("A very long description"));
    }

    #[test]
    fn old_message_spelling_still_parses() {
        match parse(&[
            "geectl",
            "remote",
            "delete-package",
            "P",
            "K",
            "--message",
            "gone",
        ]) {
            RemoteCommand::DeletePackage { message, .. } => {
                assert_eq!(message.as_deref(), Some("gone"));
            }
            other => panic!("unexpected: {other:?}"),
        }
        match parse(&["geectl", "remote", "lock", "P", "--message", "freeze"]) {
            RemoteCommand::Lock { message, .. } => {
                assert_eq!(message.as_deref(), Some("freeze"));
            }
            other => panic!("unexpected: {other:?}"),
        }
        match parse(&["geectl", "remote", "unlock", "P", "--message", "done"]) {
            RemoteCommand::Unlock { message, .. } => assert_eq!(message, "done"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    fn convert_clients<'a>(http: &'a FakeHttp) -> (ObsClient<'a>, GiteaClient<'a>) {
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

    #[test]
    fn convert_to_gitea_parses() {
        let parsed = parse(&[
            "geectl",
            "remote",
            "convert-to-gitea",
            "home:alice",
            "foo",
            "--repo",
            "bar",
            "--branch",
            "dev",
            "--description",
            "A test repo",
            "--private",
            "--org",
            "pool",
            "--gitea-instance",
            "alt",
            "--scmsync-base",
            "http://geectl-gitea-live:3000",
            "--force",
        ]);
        assert!(matches!(
            parsed,
            RemoteCommand::ConvertToGitea {
                project,
                package,
                repo: Some(ref repo),
                org: Some(ref org),
                branch: Some(ref branch),
                description: Some(ref description),
                private: true,
                gitea_instance: Some(ref instance),
                scmsync_base: Some(ref base),
                force: true,
            } if project == "home:alice"
                && package == "foo"
                && repo == "bar"
                && org == "pool"
                && branch == "dev"
                && description == "A test repo"
                && instance == "alt"
                && base == "http://geectl-gitea-live:3000"
        ));
        let parsed = parse(&["geectl", "remote", "convert-to-gitea", "home:alice", "foo"]);
        assert!(matches!(
            parsed,
            RemoteCommand::ConvertToGitea {
                repo: None,
                branch: None,
                description: None,
                private: false,
                gitea_instance: None,
                scmsync_base: None,
                force: false,
                ..
            }
        ));
    }

    #[test]
    fn convert_to_gitea_dry_run_records_the_plan_and_reads_nothing() {
        let http = FakeHttp::new();
        let (obs, gitea) = convert_clients(&http);
        let dry_run = DryRun::new(true);
        let (payload, text) = convert_to_gitea(
            &obs,
            &gitea,
            "home:alice",
            "foo",
            None,
            None,
            None,
            None,
            None,
            false,
            false,
            &dry_run,
        )
        .unwrap();
        assert_eq!(payload["project"], "home:alice");
        assert_eq!(payload["package"], "foo");
        assert_eq!(payload["git_backed"], false);
        assert_eq!(payload["repo"], "foo");
        assert_eq!(payload["branch"], "main");
        assert_eq!(payload["head"], Value::Null);
        assert_eq!(payload["scmsync_url"], Value::Null);
        assert_eq!(payload["sync_lag_secs"], Value::Null);
        assert_eq!(payload["dry_run"], true);
        let plan = payload["plan"].as_array().unwrap();
        assert_eq!(plan.len(), 5);
        assert_eq!(
            plan[0].as_str().unwrap(),
            "[dry-run] would: create Gitea repository foo under the token owner's account (public; default branch main)"
        );
        assert_eq!(
            plan[1].as_str().unwrap(),
            "[dry-run] would: download the source files of home:alice/foo"
        );
        assert_eq!(
            plan[2].as_str().unwrap(),
            "[dry-run] would: commit the source to branch main and push it to the new repository"
        );
        assert_eq!(
            plan[3].as_str().unwrap(),
            "[dry-run] would: set the package scmsync of home:alice/foo to the new repository foo#main"
        );
        assert_eq!(
            plan[4].as_str().unwrap(),
            "[dry-run] would: wait for the OBS sync to land"
        );
        assert!(text.contains(
            "dry-run: would convert package foo in project home:alice to git-backed foo (branch main)"
        ));
        assert!(http.get_calls().is_empty());
    }

    #[test]
    fn convert_to_gitea_dry_run_with_org_names_the_org_repo() {
        let http = FakeHttp::new();
        let (obs, gitea) = convert_clients(&http);
        let dry_run = DryRun::new(true);
        let (payload, text) = convert_to_gitea(
            &obs,
            &gitea,
            "home:alice",
            "foo",
            None,
            Some("pool"),
            None,
            None,
            None,
            false,
            false,
            &dry_run,
        )
        .unwrap();
        assert_eq!(payload["repo"], "pool/foo");
        assert_eq!(payload["branch"], "main");
        assert_eq!(payload["team"], "foo-maintainers");
        assert!(payload["members"].as_array().unwrap().is_empty());
        let plan = payload["plan"].as_array().unwrap();
        assert_eq!(plan.len(), 7);
        assert_eq!(
            plan[0].as_str().unwrap(),
            "[dry-run] would: create Gitea repository pool/foo (public; default branch main)"
        );
        assert_eq!(
            plan[1].as_str().unwrap(),
            "[dry-run] would: create team foo-maintainers in organization pool with write access to the new repository"
        );
        assert_eq!(
            plan[2].as_str().unwrap(),
            "[dry-run] would: copy the maintainers of home:alice/foo into team foo-maintainers"
        );
        assert_eq!(
            plan[5].as_str().unwrap(),
            "[dry-run] would: set the package scmsync of home:alice/foo to the new repository pool/foo#main"
        );
        assert!(text.contains(
            "dry-run: would convert package foo in project home:alice to git-backed pool/foo (branch main), team foo-maintainers"
        ));
        assert!(http.get_calls().is_empty());
    }

    #[test]
    fn convert_scmsync_url_defaults_to_the_clone_url() {
        assert_eq!(
            convert_scmsync_url("http://127.0.0.1:3002/alice/foo.git", None, "main").unwrap(),
            "http://127.0.0.1:3002/alice/foo.git#main"
        );
    }

    #[test]
    fn convert_scmsync_url_uses_the_base_when_set() {
        // The backend-fetchable base replaces the clone URL's base;
        // the owner, repo and branch come from the clone URL.
        assert_eq!(
            convert_scmsync_url(
                "http://127.0.0.1:3002/alice/foo.git",
                Some("http://geectl-gitea-live:3000"),
                "main"
            )
            .unwrap(),
            "http://geectl-gitea-live:3000/alice/foo#main"
        );
    }

    #[test]
    fn convert_scmsync_url_refuses_a_non_bare_base() {
        for base in [
            "http://geectl-gitea-live:3000/extra",
            "http://user:pass@geectl-gitea-live:3000",
            "http://geectl-gitea-live:3000?x=1",
            "http://geectl-gitea-live:3000#frag",
            "geectl-gitea-live:3000",
        ] {
            let err =
                convert_scmsync_url("http://127.0.0.1:3002/alice/foo.git", Some(base), "main")
                    .unwrap_err();
            assert!(
                err.to_string().contains("scmsync base URL"),
                "a non-bare base must be refused naming it; base: {base}; error: {err}"
            );
        }
    }

    #[test]
    fn convert_to_gitea_dry_run_with_scmsync_base_names_the_fetch_base() {
        let http = FakeHttp::new();
        let (obs, gitea) = convert_clients(&http);
        let dry_run = DryRun::new(true);
        let (payload, _) = convert_to_gitea(
            &obs,
            &gitea,
            "home:alice",
            "foo",
            None,
            None,
            None,
            None,
            Some("http://geectl-gitea-live:3000"),
            false,
            false,
            &dry_run,
        )
        .unwrap();
        let plan = payload["plan"].as_array().unwrap();
        assert_eq!(plan.len(), 6);
        assert_eq!(
            plan[4].as_str().unwrap(),
            "[dry-run] would: the OBS backend fetches the scmsync repo from http://geectl-gitea-live:3000"
        );
        assert_eq!(
            plan[5].as_str().unwrap(),
            "[dry-run] would: wait for the OBS sync to land"
        );
        assert!(http.get_calls().is_empty());
    }

    #[test]
    fn convert_to_gitea_refuses_an_invalid_scmsync_base_before_any_read() {
        let http = FakeHttp::new();
        let (obs, gitea) = convert_clients(&http);
        let dry_run = DryRun::new(false);
        let err = convert_to_gitea(
            &obs,
            &gitea,
            "home:alice",
            "foo",
            None,
            None,
            None,
            None,
            Some("http://geectl-gitea-live:3000/extra"),
            false,
            false,
            &dry_run,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("scmsync base URL"),
            "an invalid base must be refused naming it; error: {err}"
        );
        assert!(http.get_calls().is_empty());
    }

    #[test]
    fn convert_to_gitea_org_precheck_uses_the_org_owner() {
        // With an org the pre-check reads the repo under the org,
        // not under the token owner: no whoami read happens, and
        // an existing org repo is refused naming the org.
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_meta",
                "<package name=\"foo\" project=\"home:alice\"><title>Foo</title></package>",
            )
            .with_get_error(
                "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
                ErrorKind::NotFound,
            )
            .with_get(
                "https://example.com/api/v1/repos/pool/foo",
                "{\"owner\": {\"login\": \"pool\"}, \"name\": \"foo\", \"full_name\": \"pool/foo\", \"default_branch\": \"main\", \"private\": false, \"clone_url\": \"https://example.com/pool/foo.git\", \"ssh_url\": \"git@example.com:pool/foo.git\"}",
            );
        let (obs, gitea) = convert_clients(&http);
        let dry_run = DryRun::new(false);
        let err = convert_to_gitea(
            &obs,
            &gitea,
            "home:alice",
            "foo",
            None,
            Some("pool"),
            None,
            None,
            None,
            false,
            false,
            &dry_run,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("pool/foo"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains("already exists"),
            "unexpected error: {err}"
        );
        assert!(
            !http
                .get_calls()
                .iter()
                .any(|(url, _)| url.contains("/api/v1/user")),
            "the org pre-check must not read the token owner"
        );
    }

    fn org_team_json(id: i64, name: &str, permission: &str) -> String {
        org_team_json_units(id, name, permission, "{}")
    }

    fn org_team_json_units(id: i64, name: &str, permission: &str, units_map: &str) -> String {
        org_team_json_full(id, name, permission, units_map, false, false)
    }

    fn org_team_json_full(
        id: i64,
        name: &str,
        permission: &str,
        units_map: &str,
        includes_all_repositories: bool,
        can_create_org_repo: bool,
    ) -> String {
        format!(
            r#"{{"id": {id}, "name": "{name}", "description": "", "organization": {{"name": "pool"}}, "permission": "{permission}", "units": [], "units_map": {units_map}, "includes_all_repositories": {includes_all_repositories}, "can_create_org_repo": {can_create_org_repo}}}"#
        )
    }

    fn org_team_list_json(teams: &[String]) -> String {
        format!("[{}]", teams.join(","))
    }

    fn org_member_list_json(logins: &[&str]) -> String {
        let items: Vec<String> = logins
            .iter()
            .map(|l| format!(r#"{{"login": "{l}"}}"#))
            .collect();
        format!("[{}]", items.join(","))
    }

    fn org_user_json(login: &str) -> String {
        format!(r#"{{"login": "{login}", "full_name": "{login}", "email": "{login}@example.com"}}"#)
    }

    fn org_json(login: &str) -> String {
        format!(r#"{{"id": 4, "name": "{login}", "full_name": "{login}", "username": "{login}"}}"#)
    }

    fn org_repo_json(owner: &str, name: &str, clone_url: &str) -> String {
        format!(
            r#"{{"owner": {{"login": "{owner}"}}, "name": "{name}", "full_name": "{owner}/{name}", "default_branch": "main", "private": false, "clone_url": "{clone_url}", "ssh_url": "git@example.com:{owner}/{name}.git"}}"#
        )
    }

    fn org_created_team_json(id: i64, name: &str) -> String {
        let units = [
            "repo.code",
            "repo.issues",
            "repo.ext_issues",
            "repo.pulls",
            "repo.releases",
            "repo.wiki",
            "repo.ext_wiki",
            "repo.projects",
            "repo.packages",
            "repo.actions",
        ];
        let units_json: Vec<String> = units.iter().map(|u| format!("\"{u}\"")).collect();
        let units_map_json: Vec<String> = units
            .iter()
            .map(|u| format!("\"{u}\": \"write\""))
            .collect();
        format!(
            r#"{{"id": {id}, "name": "{name}", "description": "", "organization": {{"name": "pool"}}, "permission": "none", "units": [{}], "units_map": {{{}}}, "includes_all_repositories": false, "can_create_org_repo": false}}"#,
            units_json.join(","),
            units_map_json.join(",")
        )
    }

    const CONVERT_OWNERS_FIXTURE: &str = "<collection matches=\"1\">\
        <owner rootproject=\"home:alice\" project=\"home:alice\" package=\"foo\">\
        <person name=\"alice\" role=\"maintainer\"/>\
        <person name=\"bob\" role=\"maintainer\"/>\
        <group name=\"factory-maintainers\" role=\"maintainer\"/>\
        </owner>\
        </collection>";

    const CONVERT_OWNERS_NO_MAINTAINERS_FIXTURE: &str = "<collection matches=\"1\">\
        <owner rootproject=\"home:alice\" project=\"home:alice\" package=\"foo\">\
        <person name=\"alice\" role=\"bugowner\"/>\
        </owner>\
        </collection>";

    const CONVERT_PERSON_ALICE: &str =
        "<person><login>alice</login><email>alice@example.com</email><state>confirmed</state></person>";
    const CONVERT_PERSON_BOB: &str =
        "<person><login>bob</login><email>bob@example.com</email><state>confirmed</state></person>";
    const CONVERT_GROUP_FIXTURE: &str = "<group><title>Factory Maintainers</title>\
        <person userid=\"alice\"/><person userid=\"carol\"/></group>";

    const CONVERT_OWNERS_INVALID_FIXTURE: &str = "<collection matches=\"1\">\
        <owner rootproject=\"home:alice\" project=\"home:alice\" package=\"foo\">\
        <person name=\"alice\" role=\"maintainer\"/>\
        <person name=\"bob\" role=\"maintainer\"/>\
        <person name=\"carol\" role=\"maintainer\"/>\
        <group name=\"factory-maintainers\" role=\"maintainer\"/>\
        </owner>\
        </collection>";

    const CONVERT_PERSON_CAROL: &str =
        "<person><login>carol</login><email>carol@example.com</email><state>confirmed</state></person>";

    const CONVERT_GROUP_INVALID_FIXTURE: &str = "<group><title>Factory Maintainers</title>\
        <person userid=\"alice\"/><person userid=\"al ice\"/></group>";

    const CONVERT_OWNERS_CASE_FIXTURE: &str = "<collection matches=\"1\">\
        <owner rootproject=\"home:alice\" project=\"home:alice\" package=\"foo\">\
        <person name=\"Alice\" role=\"maintainer\"/>\
        <group name=\"factory-maintainers\" role=\"maintainer\"/>\
        </owner>\
        </collection>";

    const CONVERT_PERSON_ALICE_UPPER: &str =
        "<person><login>Alice</login><email>alice@example.com</email><state>confirmed</state></person>";

    const CONVERT_GROUP_CASE_FIXTURE: &str = "<group><title>Factory Maintainers</title>\
        <person userid=\"alice\"/></group>";

    fn convert_org_base_http() -> FakeHttp {
        FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_meta",
                "<package name=\"foo\" project=\"home:alice\"><title>Foo</title></package>",
            )
            .with_get_error(
                "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
                ErrorKind::NotFound,
            )
            .with_get_error(
                "https://example.com/api/v1/repos/pool/foo",
                ErrorKind::NotFound,
            )
    }

    fn convert_org_http() -> FakeHttp {
        convert_org_base_http()
            .with_get("https://example.com/api/v1/orgs/pool", &org_json("pool"))
            .with_get(
                "https://example.com/api/v1/orgs/pool/teams?page=1&limit=50",
                &org_team_list_json(&[org_team_json(1, "Owners", "owner")]),
            )
            .with_get("https://example.com/api/v1/user", &org_user_json("alice"))
            .with_get(
                "https://example.com/api/v1/teams/1/members?page=1&limit=50",
                &org_member_list_json(&["alice"]),
            )
            .with_get(
                "https://api.opensuse.org/search/owner?project=home%3Aalice&package=foo",
                CONVERT_OWNERS_FIXTURE,
            )
            .with_get(
                "https://api.opensuse.org/person/alice",
                CONVERT_PERSON_ALICE,
            )
            .with_get("https://api.opensuse.org/person/bob", CONVERT_PERSON_BOB)
            .with_get(
                "https://api.opensuse.org/group/factory-maintainers",
                CONVERT_GROUP_FIXTURE,
            )
            .with_get(
                "https://example.com/api/v1/users/alice",
                &org_user_json("alice"),
            )
            .with_get(
                "https://example.com/api/v1/users/bob",
                &org_user_json("bob"),
            )
            .with_get(
                "https://example.com/api/v1/users/carol",
                &org_user_json("carol"),
            )
    }

    #[test]
    fn convert_to_gitea_org_precheck_refuses_a_missing_org() {
        let http = convert_org_base_http()
            .with_get_error("https://example.com/api/v1/orgs/pool", ErrorKind::NotFound);
        let (obs, gitea) = convert_clients(&http);
        let dry_run = DryRun::new(false);
        let err = convert_to_gitea(
            &obs,
            &gitea,
            "home:alice",
            "foo",
            None,
            Some("pool"),
            None,
            None,
            None,
            false,
            true,
            &dry_run,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("does not exist"),
            "unexpected error: {err}"
        );
        assert!(http.post_calls().is_empty());
        assert!(http.put_calls().is_empty());
    }

    #[test]
    fn convert_to_gitea_org_precheck_refuses_a_reused_team_without_a_write_grant() {
        // The grant check runs in the pre-check, before any side
        // effect: no repo is created for a team that cannot hold
        // the maintainers.
        let http = convert_org_base_http()
            .with_get("https://example.com/api/v1/orgs/pool", &org_json("pool"))
            .with_get(
                "https://example.com/api/v1/orgs/pool/teams?page=1&limit=50",
                &org_team_list_json(&[
                    org_team_json(1, "Owners", "owner"),
                    org_team_json_units(7, "foo-maintainers", "none", r#"{"repo.code": "read"}"#),
                ]),
            )
            .with_get("https://example.com/api/v1/user", &org_user_json("alice"))
            .with_get(
                "https://example.com/api/v1/teams/1/members?page=1&limit=50",
                &org_member_list_json(&["alice"]),
            );
        let (obs, gitea) = convert_clients(&http);
        let dry_run = DryRun::new(false);
        let err = convert_to_gitea(
            &obs,
            &gitea,
            "home:alice",
            "foo",
            None,
            Some("pool"),
            None,
            None,
            None,
            false,
            true,
            &dry_run,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string()
                .contains("grants only read access to the repository code"),
            "unexpected error: {err}"
        );
        assert!(http.post_calls().is_empty());
        assert!(http.put_calls().is_empty());
    }

    #[test]
    fn convert_to_gitea_org_precheck_refuses_a_non_member() {
        let http = convert_org_base_http()
            .with_get("https://example.com/api/v1/orgs/pool", &org_json("pool"))
            .with_get_error(
                "https://example.com/api/v1/orgs/pool/teams?page=1&limit=50",
                ErrorKind::AuthFailed,
            );
        let (obs, gitea) = convert_clients(&http);
        let dry_run = DryRun::new(false);
        let err = convert_to_gitea(
            &obs,
            &gitea,
            "home:alice",
            "foo",
            None,
            Some("pool"),
            None,
            None,
            None,
            false,
            true,
            &dry_run,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AuthFailed);
        assert!(
            err.to_string().contains("not a member"),
            "unexpected error: {err}"
        );
        assert!(http.post_calls().is_empty());
        assert!(http.put_calls().is_empty());
    }

    #[test]
    fn convert_to_gitea_org_precheck_refuses_a_member_who_is_not_an_owner() {
        let http = convert_org_base_http()
            .with_get("https://example.com/api/v1/orgs/pool", &org_json("pool"))
            .with_get(
                "https://example.com/api/v1/orgs/pool/teams?page=1&limit=50",
                &org_team_list_json(&[org_team_json(1, "Owners", "owner")]),
            )
            .with_get("https://example.com/api/v1/user", &org_user_json("alice"))
            .with_get(
                "https://example.com/api/v1/teams/1/members?page=1&limit=50",
                &org_member_list_json(&["mallory"]),
            );
        let (obs, gitea) = convert_clients(&http);
        let dry_run = DryRun::new(false);
        let err = convert_to_gitea(
            &obs,
            &gitea,
            "home:alice",
            "foo",
            None,
            Some("pool"),
            None,
            None,
            None,
            false,
            true,
            &dry_run,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("not an owner"),
            "unexpected error: {err}"
        );
        assert!(http.post_calls().is_empty());
        assert!(http.put_calls().is_empty());
    }

    #[test]
    fn convert_to_gitea_org_precheck_refuses_without_force() {
        let http = convert_org_base_http();
        let (obs, gitea) = convert_clients(&http);
        let dry_run = DryRun::new(false);
        let err = convert_to_gitea(
            &obs,
            &gitea,
            "home:alice",
            "foo",
            None,
            Some("pool"),
            None,
            None,
            None,
            false,
            false,
            &dry_run,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("pass --force to confirm"),
            "unexpected error: {err}"
        );
        assert!(http.post_calls().is_empty());
        assert!(http.put_calls().is_empty());
    }

    #[test]
    fn convert_org_precheck_resolves_the_team_and_members() {
        let http = convert_org_http();
        let (obs, gitea) = convert_clients(&http);
        let setup =
            convert_org_precheck(&obs, &gitea, "pool", "home:alice", "foo", "foo", true).unwrap();
        assert_eq!(setup.team, "foo-maintainers");
        // alice is both a person maintainer and a group member:
        // resolved once.
        assert_eq!(setup.members, vec!["alice", "bob", "carol"]);
    }

    #[test]
    fn convert_org_precheck_refuses_an_unmapped_maintainer() {
        let http = convert_org_base_http()
            .with_get("https://example.com/api/v1/orgs/pool", &org_json("pool"))
            .with_get(
                "https://example.com/api/v1/orgs/pool/teams?page=1&limit=50",
                &org_team_list_json(&[org_team_json(1, "Owners", "owner")]),
            )
            .with_get("https://example.com/api/v1/user", &org_user_json("alice"))
            .with_get(
                "https://example.com/api/v1/teams/1/members?page=1&limit=50",
                &org_member_list_json(&["alice"]),
            )
            .with_get(
                "https://api.opensuse.org/search/owner?project=home%3Aalice&package=foo",
                CONVERT_OWNERS_FIXTURE,
            )
            .with_get(
                "https://api.opensuse.org/person/alice",
                CONVERT_PERSON_ALICE,
            )
            .with_get("https://api.opensuse.org/person/bob", CONVERT_PERSON_BOB)
            .with_get(
                "https://api.opensuse.org/group/factory-maintainers",
                CONVERT_GROUP_FIXTURE,
            )
            .with_get(
                "https://example.com/api/v1/users/alice",
                &org_user_json("alice"),
            )
            .with_get(
                "https://example.com/api/v1/users/bob",
                &org_user_json("bob"),
            )
            .with_get_error(
                "https://example.com/api/v1/users/carol",
                ErrorKind::NotFound,
            );
        let (obs, gitea) = convert_clients(&http);
        let err = convert_org_precheck(&obs, &gitea, "pool", "home:alice", "foo", "foo", true)
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("no Gitea account for carol"),
            "unexpected error: {err}"
        );
        assert!(http.post_calls().is_empty());
        assert!(http.put_calls().is_empty());
    }

    #[test]
    fn convert_org_precheck_refuses_a_package_with_no_maintainers() {
        let http = convert_org_base_http()
            .with_get("https://example.com/api/v1/orgs/pool", &org_json("pool"))
            .with_get(
                "https://example.com/api/v1/orgs/pool/teams?page=1&limit=50",
                &org_team_list_json(&[org_team_json(1, "Owners", "owner")]),
            )
            .with_get("https://example.com/api/v1/user", &org_user_json("alice"))
            .with_get(
                "https://example.com/api/v1/teams/1/members?page=1&limit=50",
                &org_member_list_json(&["alice"]),
            )
            .with_get(
                "https://api.opensuse.org/search/owner?project=home%3Aalice&package=foo",
                CONVERT_OWNERS_NO_MAINTAINERS_FIXTURE,
            )
            .with_get(
                "https://api.opensuse.org/person/alice",
                CONVERT_PERSON_ALICE,
            );
        let (obs, gitea) = convert_clients(&http);
        let err = convert_org_precheck(&obs, &gitea, "pool", "home:alice", "foo", "foo", true)
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("no OBS maintainers"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn convert_org_team_setup_creates_the_team_and_adds_the_repo_and_members() {
        let http = FakeHttp::new()
            .with_get(
                "https://example.com/api/v1/orgs/pool/teams?page=1&limit=50",
                &org_team_list_json(&[org_team_json(1, "Owners", "owner")]),
            )
            .with_post(
                "https://example.com/api/v1/orgs/pool/teams",
                &org_created_team_json(7, "foo-maintainers"),
            )
            .with_put("https://example.com/api/v1/teams/7/repos/pool/foo", "")
            .with_get(
                "https://example.com/api/v1/teams/7/repos/pool/foo",
                &org_repo_json("pool", "foo", "https://example.com/pool/foo.git"),
            )
            .with_get(
                "https://example.com/api/v1/teams/7/members?page=1&limit=50",
                "[]",
            )
            .with_put("https://example.com/api/v1/teams/7/members/alice", "")
            .with_get(
                "https://example.com/api/v1/teams/7/members/alice",
                r#"{"login": "alice"}"#,
            )
            .with_put("https://example.com/api/v1/teams/7/members/bob", "")
            .with_get(
                "https://example.com/api/v1/teams/7/members/bob",
                r#"{"login": "bob"}"#,
            );
        let (_, gitea) = convert_clients(&http);
        let setup = ConvertOrgSetup {
            team: "foo-maintainers".to_string(),
            members: vec!["alice".to_string(), "bob".to_string()],
        };
        let (team_id, created, members) =
            convert_org_team_setup(&gitea, "pool", "foo", &setup, true, &DryRun::new(false))
                .unwrap();
        assert_eq!(team_id, 7);
        assert!(created);
        assert_eq!(members, vec!["alice".to_string(), "bob".to_string()]);
        assert_eq!(http.post_calls().len(), 1);
        assert_eq!(http.put_calls().len(), 3);
    }

    #[test]
    fn convert_org_team_setup_reuses_the_team_and_adds_only_missing_members() {
        let http = FakeHttp::new()
            .with_get(
                "https://example.com/api/v1/orgs/pool/teams?page=1&limit=50",
                &org_team_list_json(&[
                    org_team_json(1, "Owners", "owner"),
                    org_team_json_units(7, "foo-maintainers", "none", r#"{"repo.code": "write"}"#),
                ]),
            )
            .with_put("https://example.com/api/v1/teams/7/repos/pool/foo", "")
            .with_get(
                "https://example.com/api/v1/teams/7/repos/pool/foo",
                &org_repo_json("pool", "foo", "https://example.com/pool/foo.git"),
            )
            .with_get(
                "https://example.com/api/v1/teams/7/members?page=1&limit=50",
                &org_member_list_json(&["alice"]),
            )
            .with_put("https://example.com/api/v1/teams/7/members/bob", "")
            .with_get(
                "https://example.com/api/v1/teams/7/members/bob",
                r#"{"login": "bob"}"#,
            );
        let (_, gitea) = convert_clients(&http);
        let setup = ConvertOrgSetup {
            team: "foo-maintainers".to_string(),
            members: vec!["alice".to_string(), "bob".to_string()],
        };
        let (team_id, created, members) =
            convert_org_team_setup(&gitea, "pool", "foo", &setup, true, &DryRun::new(false))
                .unwrap();
        assert_eq!(team_id, 7);
        assert!(!created);
        assert_eq!(members, vec!["alice".to_string(), "bob".to_string()]);
        assert!(http.post_calls().is_empty());
        assert_eq!(http.put_calls().len(), 2);
    }

    #[test]
    fn convert_org_team_setup_refuses_a_reused_team_without_a_write_grant() {
        let http = FakeHttp::new().with_get(
            "https://example.com/api/v1/orgs/pool/teams?page=1&limit=50",
            &org_team_list_json(&[
                org_team_json(1, "Owners", "owner"),
                org_team_json_units(7, "foo-maintainers", "none", r#"{"repo.code": "read"}"#),
            ]),
        );
        let (_, gitea) = convert_clients(&http);
        let setup = ConvertOrgSetup {
            team: "foo-maintainers".to_string(),
            members: vec!["alice".to_string()],
        };
        let err = convert_org_team_setup(&gitea, "pool", "foo", &setup, true, &DryRun::new(false))
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("foo-maintainers"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string()
                .contains("grants only read access to the repository code"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains("delete the repository pool/foo"),
            "unexpected error: {err}"
        );
        assert!(http.post_calls().is_empty());
        assert!(http.put_calls().is_empty());
    }

    #[test]
    fn convert_org_team_setup_refuses_a_reused_team_naming_no_grant() {
        // An empty units_map names no grant for the repo code, so
        // write access is not assumed.
        let http = FakeHttp::new().with_get(
            "https://example.com/api/v1/orgs/pool/teams?page=1&limit=50",
            &org_team_list_json(&[
                org_team_json(1, "Owners", "owner"),
                org_team_json(7, "foo-maintainers", "none"),
            ]),
        );
        let (_, gitea) = convert_clients(&http);
        let setup = ConvertOrgSetup {
            team: "foo-maintainers".to_string(),
            members: vec!["alice".to_string()],
        };
        let err = convert_org_team_setup(&gitea, "pool", "foo", &setup, true, &DryRun::new(false))
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string()
                .contains("names no grant for the repository code"),
            "unexpected error: {err}"
        );
        assert!(http.post_calls().is_empty());
        assert!(http.put_calls().is_empty());
    }

    #[test]
    fn convert_org_team_setup_attach_failure_names_the_reused_team() {
        // The repo attach fails after the team is reused: the
        // team already existed, so only the repo is deleted and
        // the re-run keeps the same --repo.
        let http = FakeHttp::new()
            .with_get(
                "https://example.com/api/v1/orgs/pool/teams?page=1&limit=50",
                &org_team_list_json(&[
                    org_team_json(1, "Owners", "owner"),
                    org_team_json_units(7, "foo-maintainers", "none", r#"{"repo.code": "write"}"#),
                ]),
            )
            .with_get(
                "https://example.com/api/v1/teams/7/members?page=1&limit=50",
                "[]",
            )
            .with_put_error_sequence(
                "https://example.com/api/v1/teams/7/repos/pool/foo",
                &[ErrorKind::ServerError],
            );
        let (_, gitea) = convert_clients(&http);
        let setup = ConvertOrgSetup {
            team: "foo-maintainers".to_string(),
            members: vec!["alice".to_string()],
        };
        let err = convert_org_team_setup(&gitea, "pool", "foo", &setup, true, &DryRun::new(false))
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
        assert!(
            err.to_string().contains("already existed before this run"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string()
                .contains("delete the repository and re-run with the same --repo"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string()
                .contains("a different --repo creates a second team"),
            "unexpected error: {err}"
        );
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn convert_org_team_setup_attach_failure_names_the_created_team() {
        let http = FakeHttp::new()
            .with_get(
                "https://example.com/api/v1/orgs/pool/teams?page=1&limit=50",
                &org_team_list_json(&[org_team_json(1, "Owners", "owner")]),
            )
            .with_post(
                "https://example.com/api/v1/orgs/pool/teams",
                &org_created_team_json(7, "foo-maintainers"),
            )
            .with_get(
                "https://example.com/api/v1/teams/7/members?page=1&limit=50",
                "[]",
            )
            .with_put_error_sequence(
                "https://example.com/api/v1/teams/7/repos/pool/foo",
                &[ErrorKind::ServerError],
            );
        let (_, gitea) = convert_clients(&http);
        let setup = ConvertOrgSetup {
            team: "foo-maintainers".to_string(),
            members: vec!["alice".to_string()],
        };
        let err = convert_org_team_setup(&gitea, "pool", "foo", &setup, true, &DryRun::new(false))
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
        assert!(
            err.to_string()
                .contains("delete the repository and the team foo-maintainers"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string()
                .contains("delete the repository and re-run with the same --repo"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn convert_org_team_setup_refuses_a_reused_team_with_an_outsider() {
        // HIGH 1: the reused team already holds mallory, who is
        // not among the resolved maintainers. The setup refuses
        // before the repo is attached to the team: no PUT runs.
        let http = FakeHttp::new()
            .with_get(
                "https://example.com/api/v1/orgs/pool/teams?page=1&limit=50",
                &org_team_list_json(&[
                    org_team_json(1, "Owners", "owner"),
                    org_team_json_units(7, "foo-maintainers", "none", r#"{"repo.code": "write"}"#),
                ]),
            )
            .with_get(
                "https://example.com/api/v1/teams/7/members?page=1&limit=50",
                &org_member_list_json(&["alice", "mallory"]),
            );
        let (_, gitea) = convert_clients(&http);
        let setup = ConvertOrgSetup {
            team: "foo-maintainers".to_string(),
            members: vec!["alice".to_string(), "bob".to_string()],
        };
        let err = convert_org_team_setup(&gitea, "pool", "foo", &setup, true, &DryRun::new(false))
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("mallory"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string()
                .contains("not among the resolved maintainers"),
            "unexpected error: {err}"
        );
        assert!(http.post_calls().is_empty());
        assert!(http.put_calls().is_empty());
    }

    #[test]
    fn convert_org_team_setup_refuses_an_over_broad_reused_team() {
        // HIGH 2: each over-broad scope refuses — access to every
        // repo, repo creation, an admin unit grant, and an admin
        // top-level level — even though the repo-code grant reads
        // write.
        for (label, team) in [
            (
                "all repositories",
                org_team_json_full(
                    7,
                    "foo-maintainers",
                    "none",
                    r#"{"repo.code": "write"}"#,
                    true,
                    false,
                ),
            ),
            (
                "repo creation",
                org_team_json_full(
                    7,
                    "foo-maintainers",
                    "none",
                    r#"{"repo.code": "write"}"#,
                    false,
                    true,
                ),
            ),
            (
                "admin unit grant",
                org_team_json_full(
                    7,
                    "foo-maintainers",
                    "none",
                    r#"{"repo.code": "admin"}"#,
                    false,
                    false,
                ),
            ),
            (
                "admin level",
                org_team_json_full(
                    7,
                    "foo-maintainers",
                    "admin",
                    r#"{"repo.code": "write"}"#,
                    false,
                    false,
                ),
            ),
            (
                "admin on another unit",
                org_team_json_full(
                    7,
                    "foo-maintainers",
                    "none",
                    r#"{"repo.code": "write", "repo.wiki": "admin"}"#,
                    false,
                    false,
                ),
            ),
            (
                "read on another unit",
                org_team_json_full(
                    7,
                    "foo-maintainers",
                    "none",
                    r#"{"repo.code": "write", "repo.issues": "read"}"#,
                    false,
                    false,
                ),
            ),
        ] {
            let http = FakeHttp::new().with_get(
                "https://example.com/api/v1/orgs/pool/teams?page=1&limit=50",
                &org_team_list_json(&[org_team_json(1, "Owners", "owner"), team]),
            );
            let (_, gitea) = convert_clients(&http);
            let setup = ConvertOrgSetup {
                team: "foo-maintainers".to_string(),
                members: vec!["alice".to_string()],
            };
            let err =
                convert_org_team_setup(&gitea, "pool", "foo", &setup, true, &DryRun::new(false))
                    .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidInput, "case: {label}");
            assert!(
                err.to_string()
                    .contains("cannot be reused for the conversion"),
                "case: {label}; unexpected error: {err}"
            );
            assert!(http.post_calls().is_empty(), "case: {label}");
            assert!(http.put_calls().is_empty(), "case: {label}");
        }
    }

    #[test]
    fn convert_org_team_setup_reuses_a_team_found_by_case() {
        // MEDIUM 1: the team find is case-insensitive, so a
        // same-named team in different case is reused, not
        // created a second time.
        let http = FakeHttp::new()
            .with_get(
                "https://example.com/api/v1/orgs/pool/teams?page=1&limit=50",
                &org_team_list_json(&[
                    org_team_json(1, "Owners", "owner"),
                    org_team_json_units(7, "FOO-maintainers", "none", r#"{"repo.code": "write"}"#),
                ]),
            )
            .with_put("https://example.com/api/v1/teams/7/repos/pool/foo", "")
            .with_get(
                "https://example.com/api/v1/teams/7/repos/pool/foo",
                &org_repo_json("pool", "foo", "https://example.com/pool/foo.git"),
            )
            .with_get(
                "https://example.com/api/v1/teams/7/members?page=1&limit=50",
                &org_member_list_json(&["alice"]),
            )
            .with_put("https://example.com/api/v1/teams/7/members/bob", "")
            .with_get(
                "https://example.com/api/v1/teams/7/members/bob",
                r#"{"login": "bob"}"#,
            );
        let (_, gitea) = convert_clients(&http);
        let setup = ConvertOrgSetup {
            team: "foo-maintainers".to_string(),
            members: vec!["alice".to_string(), "bob".to_string()],
        };
        let (team_id, created, members) =
            convert_org_team_setup(&gitea, "pool", "foo", &setup, true, &DryRun::new(false))
                .unwrap();
        assert_eq!(team_id, 7);
        assert!(!created);
        assert_eq!(members, vec!["alice".to_string(), "bob".to_string()]);
        assert!(http.post_calls().is_empty());
        assert_eq!(http.put_calls().len(), 2);
    }

    #[test]
    fn convert_org_team_setup_reports_the_server_spelling_of_members() {
        // MEDIUM 4: the returned members are the team's actual
        // membership — an existing member keeps the server's
        // spelling, and the resolved maintainers join it.
        let http = FakeHttp::new()
            .with_get(
                "https://example.com/api/v1/orgs/pool/teams?page=1&limit=50",
                &org_team_list_json(&[
                    org_team_json(1, "Owners", "owner"),
                    org_team_json_units(7, "foo-maintainers", "none", r#"{"repo.code": "write"}"#),
                ]),
            )
            .with_put("https://example.com/api/v1/teams/7/repos/pool/foo", "")
            .with_get(
                "https://example.com/api/v1/teams/7/repos/pool/foo",
                &org_repo_json("pool", "foo", "https://example.com/pool/foo.git"),
            )
            .with_get(
                "https://example.com/api/v1/teams/7/members?page=1&limit=50",
                &org_member_list_json(&["Alice"]),
            )
            .with_put("https://example.com/api/v1/teams/7/members/bob", "")
            .with_get(
                "https://example.com/api/v1/teams/7/members/bob",
                r#"{"login": "bob"}"#,
            );
        let (_, gitea) = convert_clients(&http);
        let setup = ConvertOrgSetup {
            team: "foo-maintainers".to_string(),
            members: vec!["alice".to_string(), "bob".to_string()],
        };
        let (_, _, members) =
            convert_org_team_setup(&gitea, "pool", "foo", &setup, true, &DryRun::new(false))
                .unwrap();
        assert_eq!(members, vec!["Alice".to_string(), "bob".to_string()]);
    }

    #[test]
    fn convert_org_team_setup_creation_failure_names_the_repo() {
        // MEDIUM 3: a team_list or team_create failure after the
        // repo is created names the repo and the recovery, not a
        // bare server error.
        let setup = ConvertOrgSetup {
            team: "foo-maintainers".to_string(),
            members: vec!["alice".to_string()],
        };
        let http = FakeHttp::new().with_get_error(
            "https://example.com/api/v1/orgs/pool/teams?page=1&limit=50",
            ErrorKind::ServerError,
        );
        let (_, gitea) = convert_clients(&http);
        let err = convert_org_team_setup(&gitea, "pool", "foo", &setup, true, &DryRun::new(false))
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
        assert!(
            err.to_string().contains("pool/foo"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains("delete the repository pool/foo"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains("retries the team setup"),
            "unexpected error: {err}"
        );

        let http = FakeHttp::new()
            .with_get(
                "https://example.com/api/v1/orgs/pool/teams?page=1&limit=50",
                &org_team_list_json(&[org_team_json(1, "Owners", "owner")]),
            )
            .with_post_error(
                "https://example.com/api/v1/orgs/pool/teams",
                ErrorKind::ServerError,
            );
        let (_, gitea) = convert_clients(&http);
        let err = convert_org_team_setup(&gitea, "pool", "foo", &setup, true, &DryRun::new(false))
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
        assert!(
            err.to_string().contains("pool/foo"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains("delete the repository pool/foo"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains("retries the team setup"),
            "unexpected error: {err}"
        );
        assert!(http.put_calls().is_empty());
    }

    #[test]
    fn convert_org_precheck_refuses_a_reused_team_with_an_outsider() {
        // HIGH 1, pre-check half: the reused team already holds
        // mallory, who is not a maintainer of the package. The
        // refusal lands before the repo is created: no POST or
        // PUT runs.
        let http = convert_org_base_http()
            .with_get("https://example.com/api/v1/orgs/pool", &org_json("pool"))
            .with_get(
                "https://example.com/api/v1/orgs/pool/teams?page=1&limit=50",
                &org_team_list_json(&[
                    org_team_json(1, "Owners", "owner"),
                    org_team_json_units(7, "foo-maintainers", "none", r#"{"repo.code": "write"}"#),
                ]),
            )
            .with_get("https://example.com/api/v1/user", &org_user_json("alice"))
            .with_get(
                "https://example.com/api/v1/teams/1/members?page=1&limit=50",
                &org_member_list_json(&["alice"]),
            )
            .with_get(
                "https://api.opensuse.org/search/owner?project=home%3Aalice&package=foo",
                CONVERT_OWNERS_FIXTURE,
            )
            .with_get(
                "https://api.opensuse.org/person/alice",
                CONVERT_PERSON_ALICE,
            )
            .with_get("https://api.opensuse.org/person/bob", CONVERT_PERSON_BOB)
            .with_get(
                "https://api.opensuse.org/group/factory-maintainers",
                CONVERT_GROUP_FIXTURE,
            )
            .with_get(
                "https://example.com/api/v1/users/alice",
                &org_user_json("alice"),
            )
            .with_get(
                "https://example.com/api/v1/users/bob",
                &org_user_json("bob"),
            )
            .with_get(
                "https://example.com/api/v1/users/carol",
                &org_user_json("carol"),
            )
            .with_get(
                "https://example.com/api/v1/teams/7/members?page=1&limit=50",
                &org_member_list_json(&["alice", "mallory"]),
            );
        let (obs, gitea) = convert_clients(&http);
        let err = convert_org_precheck(&obs, &gitea, "pool", "home:alice", "foo", "foo", true)
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("mallory"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string()
                .contains("not maintainers of home:alice/foo"),
            "unexpected error: {err}"
        );
        assert!(http.post_calls().is_empty());
        assert!(http.put_calls().is_empty());
    }

    #[test]
    fn convert_org_precheck_refuses_an_over_broad_reused_team() {
        // HIGH 2, pre-check half: a reused team with access to
        // every repository refuses before the repo is created —
        // and before the maintainers are even resolved.
        let http = convert_org_base_http()
            .with_get("https://example.com/api/v1/orgs/pool", &org_json("pool"))
            .with_get(
                "https://example.com/api/v1/orgs/pool/teams?page=1&limit=50",
                &org_team_list_json(&[
                    org_team_json(1, "Owners", "owner"),
                    org_team_json_full(
                        7,
                        "foo-maintainers",
                        "none",
                        r#"{"repo.code": "write"}"#,
                        true,
                        false,
                    ),
                ]),
            )
            .with_get("https://example.com/api/v1/user", &org_user_json("alice"))
            .with_get(
                "https://example.com/api/v1/teams/1/members?page=1&limit=50",
                &org_member_list_json(&["alice"]),
            );
        let (obs, gitea) = convert_clients(&http);
        let err = convert_org_precheck(&obs, &gitea, "pool", "home:alice", "foo", "foo", true)
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("every repository"),
            "unexpected error: {err}"
        );
        assert!(http.post_calls().is_empty());
        assert!(http.put_calls().is_empty());
    }

    #[test]
    fn convert_org_precheck_refuses_a_team_name_over_the_limit() {
        // MEDIUM 1: a repo name so long the derived team name
        // exceeds 255 characters refuses before any server read.
        let http = FakeHttp::new();
        let (obs, gitea) = convert_clients(&http);
        let repo = "r".repeat(250);
        let err = convert_org_precheck(&obs, &gitea, "pool", "home:alice", "foo", &repo, true)
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("invalid Gitea team name"),
            "unexpected error: {err}"
        );
        assert!(http.get_calls().is_empty());
    }

    #[test]
    fn convert_org_precheck_refuses_a_team_description_over_the_limit() {
        // MEDIUM 3: the derived team description ("Maintainers of
        // pool/<repo>") exceeds 255 characters while the team name
        // itself still fits — refused before any server read.
        let http = FakeHttp::new();
        let (obs, gitea) = convert_clients(&http);
        let repo = "r".repeat(240);
        let err = convert_org_precheck(&obs, &gitea, "pool", "home:alice", "foo", &repo, true)
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("over 255 characters"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains("shorter --org"),
            "unexpected error: {err}"
        );
        assert!(http.get_calls().is_empty());
    }

    #[test]
    fn convert_org_precheck_reports_unmapped_and_invalid_maintainers_together() {
        // MEDIUM 2: carol has no Gitea account and "al ice" is
        // not a valid Gitea login. Neither aborts the loop: one
        // error names both, before any side effect.
        let http = convert_org_base_http()
            .with_get("https://example.com/api/v1/orgs/pool", &org_json("pool"))
            .with_get(
                "https://example.com/api/v1/orgs/pool/teams?page=1&limit=50",
                &org_team_list_json(&[org_team_json(1, "Owners", "owner")]),
            )
            .with_get("https://example.com/api/v1/user", &org_user_json("alice"))
            .with_get(
                "https://example.com/api/v1/teams/1/members?page=1&limit=50",
                &org_member_list_json(&["alice"]),
            )
            .with_get(
                "https://api.opensuse.org/search/owner?project=home%3Aalice&package=foo",
                CONVERT_OWNERS_INVALID_FIXTURE,
            )
            .with_get(
                "https://api.opensuse.org/person/alice",
                CONVERT_PERSON_ALICE,
            )
            .with_get("https://api.opensuse.org/person/bob", CONVERT_PERSON_BOB)
            .with_get(
                "https://api.opensuse.org/person/carol",
                CONVERT_PERSON_CAROL,
            )
            .with_get(
                "https://api.opensuse.org/group/factory-maintainers",
                CONVERT_GROUP_INVALID_FIXTURE,
            )
            .with_get(
                "https://example.com/api/v1/users/alice",
                &org_user_json("alice"),
            )
            .with_get(
                "https://example.com/api/v1/users/bob",
                &org_user_json("bob"),
            )
            .with_get_error(
                "https://example.com/api/v1/users/carol",
                ErrorKind::NotFound,
            );
        let (obs, gitea) = convert_clients(&http);
        let err = convert_org_precheck(&obs, &gitea, "pool", "home:alice", "foo", "foo", true)
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("no Gitea account for carol"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains("invalid Gitea user names: al ice"),
            "unexpected error: {err}"
        );
        assert!(http.post_calls().is_empty());
        assert!(http.put_calls().is_empty());
    }

    #[test]
    fn convert_to_gitea_result_names_the_team_members() {
        let (payload, text) = convert_to_gitea_result(
            "home:alice",
            "foo",
            "pool/foo",
            "main",
            Some("abc123"),
            Some("https://example.com/pool/foo.git#main"),
            Some(1.5),
            Some(("foo-maintainers", &["alice".to_string(), "bob".to_string()])),
            false,
            None,
        );
        assert_eq!(payload["team"], "foo-maintainers");
        assert_eq!(payload["members"][0], "alice");
        assert_eq!(payload["members"][1], "bob");
        assert!(
            text.contains("team foo-maintainers (members alice, bob)"),
            "unexpected result line: {text}"
        );
    }

    #[test]
    fn convert_to_gitea_result_dry_run_names_the_planned_team() {
        let (payload, text) = convert_to_gitea_result(
            "home:alice",
            "foo",
            "pool/foo",
            "main",
            None,
            None,
            None,
            Some(("foo-maintainers", &[])),
            true,
            None,
        );
        assert_eq!(payload["team"], "foo-maintainers");
        assert!(payload["members"].as_array().unwrap().is_empty());
        assert!(
            text.contains("team foo-maintainers"),
            "unexpected result line: {text}"
        );
    }

    #[test]
    fn convert_org_team_setup_reuses_a_team_with_a_none_unit() {
        // A unit granting nothing is less than the created scope,
        // so it passes: the team is reused.
        let http = FakeHttp::new()
            .with_get(
                "https://example.com/api/v1/orgs/pool/teams?page=1&limit=50",
                &org_team_list_json(&[
                    org_team_json(1, "Owners", "owner"),
                    org_team_json_full(
                        7,
                        "foo-maintainers",
                        "none",
                        r#"{"repo.code": "write", "repo.wiki": "none"}"#,
                        false,
                        false,
                    ),
                ]),
            )
            .with_put("https://example.com/api/v1/teams/7/repos/pool/foo", "")
            .with_get(
                "https://example.com/api/v1/teams/7/repos/pool/foo",
                &org_repo_json("pool", "foo", "https://example.com/pool/foo.git"),
            )
            .with_get(
                "https://example.com/api/v1/teams/7/members?page=1&limit=50",
                &org_member_list_json(&["alice"]),
            )
            .with_put("https://example.com/api/v1/teams/7/members/bob", "")
            .with_get(
                "https://example.com/api/v1/teams/7/members/bob",
                r#"{"login": "bob"}"#,
            );
        let (_, gitea) = convert_clients(&http);
        let setup = ConvertOrgSetup {
            team: "foo-maintainers".to_string(),
            members: vec!["alice".to_string(), "bob".to_string()],
        };
        let (team_id, created, members) =
            convert_org_team_setup(&gitea, "pool", "foo", &setup, true, &DryRun::new(false))
                .unwrap();
        assert_eq!(team_id, 7);
        assert!(!created);
        assert_eq!(members, vec!["alice".to_string(), "bob".to_string()]);
        assert!(http.post_calls().is_empty());
        assert_eq!(http.put_calls().len(), 2);
    }

    #[test]
    fn convert_org_team_setup_refuses_an_unknown_access_level_unquoted() {
        // An unknown level is named without quotes in the refusal.
        let http = FakeHttp::new().with_get(
            "https://example.com/api/v1/orgs/pool/teams?page=1&limit=50",
            &org_team_list_json(&[
                org_team_json(1, "Owners", "owner"),
                org_team_json_full(
                    7,
                    "foo-maintainers",
                    "none",
                    r#"{"repo.code": "bogus"}"#,
                    false,
                    false,
                ),
            ]),
        );
        let (_, gitea) = convert_clients(&http);
        let setup = ConvertOrgSetup {
            team: "foo-maintainers".to_string(),
            members: vec!["alice".to_string()],
        };
        let err = convert_org_team_setup(&gitea, "pool", "foo", &setup, true, &DryRun::new(false))
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("unknown access level bogus"),
            "unexpected error: {err}"
        );
        assert!(http.post_calls().is_empty());
        assert!(http.put_calls().is_empty());
    }

    #[test]
    fn convert_to_gitea_dry_run_refuses_a_team_name_over_the_limit() {
        // The dry-run path validates the derived team too: a repo
        // name so long the team name exceeds 255 characters
        // refuses instead of planning a team the live run would
        // refuse.
        let http = FakeHttp::new();
        let (obs, gitea) = convert_clients(&http);
        let dry_run = DryRun::new(true);
        let repo = "r".repeat(250);
        let err = convert_to_gitea(
            &obs,
            &gitea,
            "home:alice",
            "foo",
            Some(&repo),
            Some("pool"),
            None,
            None,
            None,
            false,
            false,
            &dry_run,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("invalid Gitea team name"),
            "unexpected error: {err}"
        );
        assert!(http.get_calls().is_empty());
    }

    #[test]
    fn convert_org_precheck_resolves_a_login_in_two_cases_once() {
        // The same login as a person ("Alice") and a group member
        // ("alice") resolves once: one user read, one member.
        let http = convert_org_base_http()
            .with_get("https://example.com/api/v1/orgs/pool", &org_json("pool"))
            .with_get(
                "https://example.com/api/v1/orgs/pool/teams?page=1&limit=50",
                &org_team_list_json(&[org_team_json(1, "Owners", "owner")]),
            )
            .with_get("https://example.com/api/v1/user", &org_user_json("alice"))
            .with_get(
                "https://example.com/api/v1/teams/1/members?page=1&limit=50",
                &org_member_list_json(&["alice"]),
            )
            .with_get(
                "https://api.opensuse.org/search/owner?project=home%3Aalice&package=foo",
                CONVERT_OWNERS_CASE_FIXTURE,
            )
            .with_get(
                "https://api.opensuse.org/person/Alice",
                CONVERT_PERSON_ALICE_UPPER,
            )
            .with_get(
                "https://api.opensuse.org/group/factory-maintainers",
                CONVERT_GROUP_CASE_FIXTURE,
            )
            .with_get(
                "https://example.com/api/v1/users/Alice",
                &org_user_json("alice"),
            );
        let (obs, gitea) = convert_clients(&http);
        let setup =
            convert_org_precheck(&obs, &gitea, "pool", "home:alice", "foo", "foo", true).unwrap();
        assert_eq!(setup.members, vec!["alice".to_string()]);
        assert_eq!(
            http.get_calls()
                .iter()
                .filter(|(url, _)| url == "https://example.com/api/v1/users/Alice")
                .count(),
            1
        );
    }

    #[test]
    fn convert_to_gitea_post_create_failure_names_the_orphaned_repo_and_team() {
        // The clone URL is refused before git runs, so the push
        // itself never executes — but the failure lands in the
        // same post-create wrapper a failed push lands in: the
        // repo (and the team, created by this run) stay behind,
        // and the error names both with the recovery.
        let http = convert_org_http()
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo",
                "<directory name=\"home:alice/foo\" rev=\"1\" vrev=\"1\" srcmd5=\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"><entry name=\"foo.spec\" md5=\"9444ad22a238286bca9bf649b2aef01d\" size=\"10\" mtime=\"1700000000\"/></directory>",
            )
            .with_get_to_file(
                "https://api.opensuse.org/source/home:alice/foo/foo.spec?expand=1&rev=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                b"Name: foo\n",
            )
            .with_post(
                "https://example.com/api/v1/orgs/pool/repos",
                &org_repo_json("pool", "foo", "https://example.com/pool/foo.git?x=1"),
            )
            .with_post(
                "https://example.com/api/v1/orgs/pool/teams",
                &org_created_team_json(7, "foo-maintainers"),
            )
            .with_put("https://example.com/api/v1/teams/7/repos/pool/foo", "")
            .with_get(
                "https://example.com/api/v1/teams/7/repos/pool/foo",
                &org_repo_json("pool", "foo", "https://example.com/pool/foo.git"),
            )
            .with_get(
                "https://example.com/api/v1/teams/7/members?page=1&limit=50",
                "[]",
            )
            .with_put("https://example.com/api/v1/teams/7/members/alice", "")
            .with_get(
                "https://example.com/api/v1/teams/7/members/alice",
                r#"{"login": "alice"}"#,
            )
            .with_put("https://example.com/api/v1/teams/7/members/bob", "")
            .with_get(
                "https://example.com/api/v1/teams/7/members/bob",
                r#"{"login": "bob"}"#,
            )
            .with_put("https://example.com/api/v1/teams/7/members/carol", "")
            .with_get(
                "https://example.com/api/v1/teams/7/members/carol",
                r#"{"login": "carol"}"#,
            );
        let (obs, gitea) = convert_clients(&http);
        let dry_run = DryRun::new(false);
        let err = convert_to_gitea(
            &obs,
            &gitea,
            "home:alice",
            "foo",
            None,
            Some("pool"),
            None,
            None,
            None,
            false,
            true,
            &dry_run,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
        assert!(
            err.to_string().contains("pool/foo"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains("foo-maintainers"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string()
                .contains("delete the repository and the team foo-maintainers"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn convert_poll_sync_times_out_naming_the_last_read_error() {
        let http = FakeHttp::new().with_get_error(
            "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
            ErrorKind::NotFound,
        );
        let (obs, _) = convert_clients(&http);
        let err = convert_poll_sync(
            &obs,
            "home:alice",
            "foo",
            "abcdef1234567890abcdef1234567890abcdef12",
            "https://example.com/foo#main",
            &|_| false,
            Duration::from_millis(50),
            Duration::from_millis(10),
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Timeout);
        assert!(
            err.to_string().contains("did not sync it within"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains("the last sync read failed"),
            "unexpected error: {err}"
        );
        assert_eq!(
            err.remediation_opt(),
            Some("the package is already wired to the repository; re-trigger the sync with `geectl --live service trigger home:alice foo`"),
            "the timeout must name the re-trigger as its fix; remediation: {:?}",
            err.remediation_opt()
        );
    }

    #[test]
    fn convert_poll_sync_returns_when_the_head_lands() {
        let head = "abcdef1234567890abcdef1234567890abcdef12";
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
            &format!("mtime: 1763900000\ncommit: {head}\nurl: https://example.com/pool/foo.git\nrevision: main\n"),
        );
        let (obs, _) = convert_clients(&http);
        let (lag, synced) = convert_poll_sync(
            &obs,
            "home:alice",
            "foo",
            head,
            "https://example.com/pool/foo.git#main",
            &|commit| commit == head,
            Duration::from_millis(50),
            Duration::from_millis(10),
        )
        .unwrap();
        assert!(lag < 1.0, "unexpected lag: {lag}");
        assert_eq!(synced, head, "the poll must return the synced head");
    }

    #[test]
    fn convert_poll_sync_accepts_a_descendant_head() {
        let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let newer = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
            &format!("mtime: 1763900000\ncommit: {newer}\nurl: https://example.com/pool/foo.git\nrevision: main\n"),
        );
        let (obs, _) = convert_clients(&http);
        let (lag, synced) = convert_poll_sync(
            &obs,
            "home:alice",
            "foo",
            head,
            "https://example.com/pool/foo.git#main",
            &|commit| commit == head || commit == newer,
            Duration::from_millis(50),
            Duration::from_millis(10),
        )
        .unwrap();
        assert!(lag < 1.0, "unexpected lag: {lag}");
        assert_eq!(
            synced, newer,
            "the poll must return the newer synced head, not the pushed head"
        );
    }

    #[test]
    fn convert_poll_sync_keeps_polling_an_unrelated_head() {
        let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let other = "cccccccccccccccccccccccccccccccccccccccc";
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
            &format!("mtime: 1763900000\ncommit: {other}\nurl: https://example.com/pool/foo.git\nrevision: main\n"),
        );
        let (obs, _) = convert_clients(&http);
        let err = convert_poll_sync(
            &obs,
            "home:alice",
            "foo",
            head,
            "https://example.com/pool/foo.git#main",
            &|commit| commit == head,
            Duration::from_millis(50),
            Duration::from_millis(10),
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Timeout);
    }

    #[test]
    fn convert_poll_sync_keeps_polling_a_symbolic_synced_commit() {
        // The obsinfo commit is server data: a branch name must
        // never be accepted, even by a permissive currency check —
        // the SHA gate, not the check, rejects it.
        let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
            "mtime: 1763900000\ncommit: main\nurl: https://example.com/pool/foo.git\nrevision: main\n",
        );
        let (obs, _) = convert_clients(&http);
        let err = convert_poll_sync(
            &obs,
            "home:alice",
            "foo",
            head,
            "https://example.com/pool/foo.git#main",
            &|_| true,
            Duration::from_millis(50),
            Duration::from_millis(10),
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Timeout);
    }

    #[test]
    fn convert_poll_sync_keeps_polling_an_option_shaped_synced_commit() {
        // An option-shaped server value must never reach the
        // ancestry check as an argument: it is "not yet", never
        // an acceptance, even for a permissive currency check.
        let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
            "mtime: 1763900000\ncommit: --is-ancestor\nurl: https://example.com/pool/foo.git\nrevision: main\n",
        );
        let (obs, _) = convert_clients(&http);
        let err = convert_poll_sync(
            &obs,
            "home:alice",
            "foo",
            head,
            "https://example.com/pool/foo.git#main",
            &|_| true,
            Duration::from_millis(50),
            Duration::from_millis(10),
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Timeout);
    }

    #[test]
    fn convert_poll_sync_fails_fast_when_the_wire_changes() {
        // A concurrent convert overwrote this convert's wire: the
        // OBS side syncs the winner's head, so the poll must fail
        // as became-git-backed on the first re-read, not burn the
        // full timeout and fail as a timeout.
        let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let other = "cccccccccccccccccccccccccccccccccccccccc";
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
            &format!("mtime: 1763900000\ncommit: {other}\nurl: https://example.com/other\nrevision: main\n"),
        );
        let (obs, _) = convert_clients(&http);
        let err = convert_poll_sync(
            &obs,
            "home:alice",
            "foo",
            head,
            "https://example.com/foo#main",
            &|commit| commit == head,
            Duration::from_millis(50),
            Duration::from_millis(10),
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string()
                .contains("became git-backed while converting"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains("https://example.com/other#main"),
            "the refusal must name the wired repo; error: {err}"
        );
    }

    #[test]
    fn convert_poll_sync_timeout_names_the_last_seen_commit() {
        // The OBS side synced a commit that is not the pushed
        // head, and the wire still names this convert's repo: the
        // timeout must say which commit it synced, not only that
        // the push did not land — and its remediation must name
        // re-pushing the head, not deleting the repo: the package
        // is wired to this repository, so the synced commit is
        // unexpected here, not another repo's head.
        let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let other = "cccccccccccccccccccccccccccccccccccccccc";
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
            &format!("mtime: 1763900000\ncommit: {other}\nurl: https://example.com/pool/foo.git\nrevision: main\n"),
        );
        let (obs, _) = convert_clients(&http);
        let err = convert_poll_sync(
            &obs,
            "home:alice",
            "foo",
            head,
            "https://example.com/pool/foo.git#main",
            &|commit| commit == head,
            Duration::from_millis(50),
            Duration::from_millis(10),
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Timeout);
        assert!(
            err.to_string()
                .contains(&format!("last synced commit {other}, not the pushed head")),
            "unexpected error: {err}"
        );
        assert_eq!(
            err.remediation_opt(),
            Some("the OBS side synced commit cccccccccccccccccccccccccccccccccccccccc, not the pushed head aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa: the package synced an unexpected commit on this repository; re-push the head and re-trigger the sync with `geectl --live service trigger home:alice foo`"),
            "the timeout must name the re-push, not the orphan repo; remediation: {:?}",
            err.remediation_opt()
        );
    }

    #[test]
    fn convert_poll_sync_timeout_rereads_the_wire_before_naming_the_orphan_repo() {
        // The wire changed to another repo after the last
        // successful re-read, and every poll read after that
        // failed, so the fail-fast never fired: the timeout must
        // re-read the wire once more and name the orphan repo
        // only because that re-read names another repo. A zero
        // timeout makes the deadline land after exactly one poll
        // iteration, so the three GETs answer from the sequence
        // in order: the poll read, the fail-fast re-read, then
        // the timeout re-read.
        let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let other = "cccccccccccccccccccccccccccccccccccccccc";
        let this_repo = format!(
            "mtime: 1763900000\ncommit: {other}\nurl: https://example.com/pool/foo.git\nrevision: main\n"
        );
        let other_repo = format!(
            "mtime: 1763900000\ncommit: {other}\nurl: https://example.com/other\nrevision: main\n"
        );
        let http = FakeHttp::new().with_get_sequence(
            "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
            &[&this_repo, &this_repo, &other_repo],
        );
        let (obs, _) = convert_clients(&http);
        let err = convert_poll_sync(
            &obs,
            "home:alice",
            "foo",
            head,
            "https://example.com/pool/foo.git#main",
            &|commit| commit == head,
            Duration::ZERO,
            Duration::from_millis(10),
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Timeout);
        assert_eq!(
            err.remediation_opt(),
            Some("the OBS side synced commit cccccccccccccccccccccccccccccccccccccccc, not the pushed head aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa: the package is wired to another repository; delete the created repository instead of re-triggering the sync"),
            "the timeout must name the orphan repo when the timeout re-read names another repo; remediation: {:?}",
            err.remediation_opt()
        );
    }

    #[test]
    fn convert_poll_sync_timeout_names_the_repush_when_the_wire_cannot_be_reread() {
        // The obsinfo body carries a commit but no url or
        // revision, so every re-read fails as unusable while the
        // poll reads succeed: the wire cannot be proven foreign
        // at timeout time, so the timeout must name re-pushing
        // the head, not deleting the repo.
        let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let other = "cccccccccccccccccccccccccccccccccccccccc";
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
            &format!("mtime: 1763900000\ncommit: {other}\n"),
        );
        let (obs, _) = convert_clients(&http);
        let err = convert_poll_sync(
            &obs,
            "home:alice",
            "foo",
            head,
            "https://example.com/pool/foo.git#main",
            &|commit| commit == head,
            Duration::from_millis(50),
            Duration::from_millis(10),
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Timeout);
        assert!(
            err.to_string()
                .contains(&format!("last synced commit {other}, not the pushed head")),
            "unexpected error: {err}"
        );
        assert_eq!(
            err.remediation_opt(),
            Some("the OBS side synced commit cccccccccccccccccccccccccccccccccccccccc, not the pushed head aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa: the package synced an unexpected commit on this repository; re-push the head and re-trigger the sync with `geectl --live service trigger home:alice foo`"),
            "the timeout must name the re-push when the wire cannot be re-read; remediation: {:?}",
            err.remediation_opt()
        );
    }

    #[test]
    fn convert_push_wire_recovery_names_the_trigger_on_a_sync_timeout() {
        let err = GeectlError::new(ErrorKind::Timeout, "the push landed")
            .with_remediation(
                "the package is already wired to the repository; re-trigger the sync with `geectl --live service trigger home:alice foo`",
            );
        let (team_note, recovery) = convert_push_wire_recovery(&err, &None);
        assert!(team_note.is_empty(), "no team, no note: {team_note}");
        assert!(
            recovery.contains("geectl --live service trigger home:alice foo"),
            "the recovery must name the re-trigger; recovery: {recovery}"
        );
        assert!(
            !recovery.contains("delete the repository"),
            "the recovery must not name the non-converging delete; recovery: {recovery}"
        );
    }

    #[test]
    fn convert_push_wire_recovery_keeps_delete_and_rerun_without_a_remediation() {
        let err = GeectlError::new(ErrorKind::Timeout, "the push landed");
        let (team_note, recovery) = convert_push_wire_recovery(&err, &None);
        assert!(team_note.is_empty(), "no team, no note: {team_note}");
        assert_eq!(
            recovery, "delete the repository, or re-run with --repo",
            "without its own remediation the timeout keeps the generic recovery"
        );
    }

    #[test]
    fn convert_push_wire_recovery_keeps_the_team_note_on_a_timeout() {
        let err = GeectlError::new(ErrorKind::Timeout, "the push landed")
            .with_remediation(
                "the package is already wired to the repository; re-trigger the sync with `geectl --live service trigger home:alice foo`",
            );
        let org_team = Some((
            "foo-maintainers".to_string(),
            vec!["alice".to_string()],
            true,
        ));
        let (team_note, recovery) = convert_push_wire_recovery(&err, &org_team);
        assert!(
            team_note.contains("foo-maintainers"),
            "the team note must survive the timeout override; note: {team_note}"
        );
        assert!(
            recovery.contains("geectl --live service trigger home:alice foo"),
            "the recovery must still name the re-trigger; recovery: {recovery}"
        );
    }

    #[test]
    fn convert_push_wire_recovery_names_the_wired_repo_on_a_became_git_backed_failure() {
        // The loser of a concurrent convert: the package is wired
        // to the winner's repo, so the recovery names the wired
        // repo and the orphan repo to delete — never the re-run,
        // which refuses as already git-backed.
        let err = GeectlError::new(
            ErrorKind::InvalidInput,
            "package home:alice/foo became git-backed while converting (scmsync: https://example.com/other#main); nothing to convert",
        );
        let (team_note, recovery) = convert_push_wire_recovery(&err, &None);
        assert!(team_note.is_empty(), "no team, no note: {team_note}");
        assert!(
            recovery.contains("delete your orphan repository"),
            "the recovery must name the orphan repo; recovery: {recovery}"
        );
        assert!(
            recovery.contains("the package is wired to https://example.com/other#main"),
            "the recovery must name the wired repo; recovery: {recovery}"
        );
        assert!(
            !recovery.contains("re-run"),
            "the recovery must not suggest the re-run; recovery: {recovery}"
        );
    }

    #[test]
    fn convert_push_wire_recovery_names_the_wired_repo_and_team_on_a_became_git_backed_failure() {
        let err = GeectlError::new(
            ErrorKind::InvalidInput,
            "package home:alice/foo became git-backed while converting (scmsync: https://example.com/other#main); nothing to convert",
        );
        let org_team = Some((
            "foo-maintainers".to_string(),
            vec!["alice".to_string()],
            true,
        ));
        let (team_note, recovery) = convert_push_wire_recovery(&err, &org_team);
        assert!(
            team_note.contains("foo-maintainers"),
            "the team note must survive; note: {team_note}"
        );
        assert!(
            recovery.contains("delete the repository and the team foo-maintainers"),
            "the recovery must name the team to delete; recovery: {recovery}"
        );
        assert!(
            recovery.contains("the package is wired to https://example.com/other#main"),
            "the recovery must name the wired repo; recovery: {recovery}"
        );
        assert!(
            !recovery.contains("re-run"),
            "the recovery must not suggest the re-run; recovery: {recovery}"
        );
    }

    #[test]
    fn convert_push_wire_recovery_keeps_the_team_note_on_a_became_git_backed_failure() {
        let err = GeectlError::new(
            ErrorKind::InvalidInput,
            "package home:alice/foo became git-backed while converting (scmsync: https://example.com/other#main); nothing to convert",
        );
        let org_team = Some((
            "foo-maintainers".to_string(),
            vec!["alice".to_string()],
            false,
        ));
        let (team_note, recovery) = convert_push_wire_recovery(&err, &org_team);
        assert!(
            team_note.contains("already existed before this run"),
            "the team note must say the team pre-existed; note: {team_note}"
        );
        assert!(
            recovery.contains(
                "delete the repository; the package is wired to https://example.com/other#main"
            ),
            "the recovery must name the wired repo; recovery: {recovery}"
        );
        assert!(
            !recovery.contains("re-run"),
            "the recovery must not suggest the re-run; recovery: {recovery}"
        );
    }

    #[test]
    fn convert_push_wire_recovery_keeps_delete_and_rerun_for_other_invalid_input() {
        // Only a became-git-backed failure rewrites the recovery:
        // any other refusal after the repo creation keeps the
        // delete/re-run text.
        let err = GeectlError::new(
            ErrorKind::InvalidInput,
            "package home:alice/foo is linked; its source lives in another package and cannot be converted",
        );
        let (team_note, recovery) = convert_push_wire_recovery(&err, &None);
        assert!(team_note.is_empty(), "no team, no note: {team_note}");
        assert_eq!(
            recovery, "delete the repository, or re-run with --repo",
            "a non-became refusal keeps the generic recovery"
        );
    }

    #[test]
    fn convert_push_wire_wrap_error_propagates_the_timeout_remediation() {
        // The wrapped timeout error must carry the re-trigger as
        // its remediation field, not only inside the long context
        // string: a remediation-field-only consumer otherwise
        // sees the kind's generic "retry" line, which does not
        // converge for a timed-out convert.
        let err = GeectlError::new(ErrorKind::Timeout, "the push landed")
            .with_remediation(
                "the package is already wired to the repository; re-trigger the sync with `geectl --live service trigger home:alice foo`",
            );
        let wrapped = convert_push_wire_wrap_error(err, &None, "alice/foo");
        assert_eq!(wrapped.kind(), ErrorKind::Timeout);
        assert!(
            wrapped
                .to_string()
                .contains("conversion failed after creating Gitea repository alice/foo"),
            "unexpected error: {wrapped}"
        );
        assert!(
            wrapped
                .to_string()
                .contains("geectl --live service trigger home:alice foo"),
            "the wrapped context must still name the re-trigger; error: {wrapped}"
        );
        assert_eq!(
            wrapped.remediation_opt(),
            Some("the package is already wired to the repository; re-trigger the sync with `geectl --live service trigger home:alice foo`"),
            "the wrapped error must carry the trigger as its remediation; remediation: {:?}",
            wrapped.remediation_opt()
        );
    }

    #[test]
    fn convert_push_wire_wrap_error_keeps_no_remediation_without_one() {
        let err = GeectlError::new(ErrorKind::Timeout, "the push landed");
        let wrapped = convert_push_wire_wrap_error(err, &None, "alice/foo");
        assert_eq!(wrapped.kind(), ErrorKind::Timeout);
        assert_eq!(
            wrapped.remediation_opt(),
            None,
            "without an inner remediation the wrapped error carries none"
        );
        assert!(
            wrapped
                .to_string()
                .contains("delete the repository, or re-run with --repo"),
            "unexpected error: {wrapped}"
        );
    }

    #[test]
    fn convert_to_gitea_dry_run_validates_names() {
        let http = FakeHttp::new();
        let (obs, gitea) = convert_clients(&http);
        let dry_run = DryRun::new(true);
        let err = convert_to_gitea(
            &obs,
            &gitea,
            "not a project!",
            "foo",
            None,
            None,
            None,
            None,
            None,
            false,
            false,
            &dry_run,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        let err = convert_to_gitea(
            &obs,
            &gitea,
            "home:alice",
            "foo",
            Some("bad repo!"),
            None,
            None,
            None,
            None,
            false,
            false,
            &dry_run,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        let err = convert_to_gitea(
            &obs,
            &gitea,
            "home:alice",
            "foo",
            None,
            Some("bad org!"),
            None,
            None,
            None,
            false,
            false,
            &dry_run,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn convert_to_gitea_refuses_an_already_git_backed_package() {
        let obsinfo = "mtime: 1774534342\ncommit: abcdef1234567890abcdef1234567890abcdef12\nurl: https://example.com/foo\nrevision: main\ntrackingbranch: main\n";
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_meta",
                "<package name=\"foo\" project=\"home:alice\"><title>Foo</title></package>",
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
                obsinfo,
            );
        let (obs, gitea) = convert_clients(&http);
        let dry_run = DryRun::new(false);
        let err = convert_to_gitea(
            &obs,
            &gitea,
            "home:alice",
            "foo",
            None,
            None,
            None,
            None,
            None,
            false,
            false,
            &dry_run,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("already git-backed"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains("https://example.com/foo#main"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn convert_to_gitea_refuses_an_existing_gitea_repo() {
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_meta",
                "<package name=\"foo\" project=\"home:alice\"><title>Foo</title></package>",
            )
            .with_get_error(
                "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
                ErrorKind::NotFound,
            )
            .with_get("https://example.com/api/v1/user", "{\"login\": \"alice\"}")
            .with_get(
                "https://example.com/api/v1/repos/alice/foo",
                "{\"owner\": {\"login\": \"alice\"}, \"name\": \"foo\", \"full_name\": \"alice/foo\", \"default_branch\": \"main\", \"private\": false, \"clone_url\": \"https://example.com/alice/foo.git\", \"ssh_url\": \"git@example.com:alice/foo.git\"}",
            );
        let (obs, gitea) = convert_clients(&http);
        let dry_run = DryRun::new(false);
        let err = convert_to_gitea(
            &obs,
            &gitea,
            "home:alice",
            "foo",
            None,
            None,
            None,
            None,
            None,
            false,
            false,
            &dry_run,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("already exists"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn convert_to_gitea_refuses_a_missing_gitea_token() {
        let http = FakeHttp::new();
        let obs = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let gitea = GiteaClient::with_base_planning(&http, "https://example.com").unwrap();
        let dry_run = DryRun::new(false);
        let err = convert_to_gitea(
            &obs,
            &gitea,
            "home:alice",
            "foo",
            None,
            None,
            None,
            None,
            None,
            false,
            false,
            &dry_run,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ConfigError);
        assert!(http.get_calls().is_empty());
    }

    #[test]
    fn convert_to_gitea_refuses_a_linked_package() {
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_meta",
                "<package name=\"foo\" project=\"home:alice\"><title>Foo</title></package>",
            )
            .with_get_error(
                "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
                ErrorKind::NotFound,
            )
            .with_get("https://example.com/api/v1/user", "{\"login\": \"alice\"}")
            .with_get_error(
                "https://example.com/api/v1/repos/alice/foo",
                ErrorKind::NotFound,
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo",
                "<directory name=\"home:alice/foo\" rev=\"1\" vrev=\"1\" srcmd5=\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"><entry name=\"_link\" md5=\"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\" size=\"5\" mtime=\"1700000000\"/><linkinfo project=\"home:alice\" package=\"foo\"/></directory>",
            );
        let (obs, gitea) = convert_clients(&http);
        let dry_run = DryRun::new(false);
        let err = convert_to_gitea(
            &obs,
            &gitea,
            "home:alice",
            "foo",
            None,
            None,
            None,
            None,
            None,
            false,
            false,
            &dry_run,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("is linked"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn convert_to_gitea_refuses_an_empty_package() {
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_meta",
                "<package name=\"foo\" project=\"home:alice\"><title>Foo</title></package>",
            )
            .with_get_error(
                "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
                ErrorKind::NotFound,
            )
            .with_get("https://example.com/api/v1/user", "{\"login\": \"alice\"}")
            .with_get_error(
                "https://example.com/api/v1/repos/alice/foo",
                ErrorKind::NotFound,
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo",
                "<directory name=\"home:alice/foo\" rev=\"1\" vrev=\"1\" srcmd5=\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"></directory>",
            );
        let (obs, gitea) = convert_clients(&http);
        let dry_run = DryRun::new(false);
        let err = convert_to_gitea(
            &obs,
            &gitea,
            "home:alice",
            "foo",
            None,
            None,
            None,
            None,
            None,
            false,
            false,
            &dry_run,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("has no source files"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn convert_to_gitea_refuses_a_backslash_filename() {
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_meta",
                "<package name=\"foo\" project=\"home:alice\"><title>Foo</title></package>",
            )
            .with_get_error(
                "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
                ErrorKind::NotFound,
            )
            .with_get("https://example.com/api/v1/user", "{\"login\": \"alice\"}")
            .with_get_error(
                "https://example.com/api/v1/repos/alice/foo",
                ErrorKind::NotFound,
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo",
                "<directory name=\"home:alice/foo\" rev=\"1\" vrev=\"1\" srcmd5=\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"><entry name=\"evil\\file.spec\" md5=\"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\" size=\"5\" mtime=\"1700000000\"/></directory>",
            );
        let (obs, gitea) = convert_clients(&http);
        let dry_run = DryRun::new(false);
        let err = convert_to_gitea(
            &obs,
            &gitea,
            "home:alice",
            "foo",
            None,
            None,
            None,
            None,
            None,
            false,
            false,
            &dry_run,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string()
                .contains("invalid file name in the directory listing"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn convert_to_gitea_refuses_case_colliding_filenames() {
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_meta",
                "<package name=\"foo\" project=\"home:alice\"><title>Foo</title></package>",
            )
            .with_get_error(
                "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
                ErrorKind::NotFound,
            )
            .with_get("https://example.com/api/v1/user", "{\"login\": \"alice\"}")
            .with_get_error(
                "https://example.com/api/v1/repos/alice/foo",
                ErrorKind::NotFound,
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo",
                "<directory name=\"home:alice/foo\" rev=\"1\" vrev=\"1\" srcmd5=\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"><entry name=\"Foo.spec\" md5=\"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\" size=\"5\" mtime=\"1700000000\"/><entry name=\"foo.spec\" md5=\"cccccccccccccccccccccccccccccccc\" size=\"5\" mtime=\"1700000000\"/></directory>",
            );
        let (obs, gitea) = convert_clients(&http);
        let dry_run = DryRun::new(false);
        let err = convert_to_gitea(
            &obs,
            &gitea,
            "home:alice",
            "foo",
            None,
            None,
            None,
            None,
            None,
            false,
            false,
            &dry_run,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("collide case-insensitively"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn convert_to_gitea_refuses_a_listing_without_srcmd5() {
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_meta",
                "<package name=\"foo\" project=\"home:alice\"><title>Foo</title></package>",
            )
            .with_get_error(
                "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
                ErrorKind::NotFound,
            )
            .with_get("https://example.com/api/v1/user", "{\"login\": \"alice\"}")
            .with_get_error(
                "https://example.com/api/v1/repos/alice/foo",
                ErrorKind::NotFound,
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo",
                "<directory name=\"home:alice/foo\" rev=\"1\" vrev=\"1\"><entry name=\"foo.spec\" md5=\"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\" size=\"5\" mtime=\"1700000000\"/></directory>",
            );
        let (obs, gitea) = convert_clients(&http);
        let dry_run = DryRun::new(false);
        let err = convert_to_gitea(
            &obs,
            &gitea,
            "home:alice",
            "foo",
            None,
            None,
            None,
            None,
            None,
            false,
            false,
            &dry_run,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
        assert!(
            err.to_string().contains("carries no srcmd5"),
            "unexpected error: {err}"
        );
    }

    fn convert_obsinfo_body(commit: &str, tracking: Option<&str>) -> String {
        let tracking = tracking
            .map(|branch| format!("trackingbranch: {branch}\n"))
            .unwrap_or_default();
        format!(
            "mtime: 1\ncommit: {commit}\nurl: https://example.com/foo\nrevision: main\n{tracking}"
        )
    }

    fn convert_meta_body(scmsync: &str) -> String {
        format!(
            "<package name=\"foo\" project=\"home:alice\"><title>Foo</title><scmsync>{scmsync}</scmsync></package>"
        )
    }

    #[test]
    fn confirm_convert_sync_accepts_the_tracked_branch() {
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_meta",
                &convert_meta_body("https://example.com/foo#main"),
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
                &convert_obsinfo_body("abcdef1234567890abcdef1234567890abcdef12", Some("main")),
            );
        let obs = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        confirm_convert_sync(
            &obs,
            "home:alice",
            "foo",
            "main",
            "abcdef1234567890abcdef1234567890abcdef12",
            "abcdef1234567890abcdef1234567890abcdef12",
            "https://example.com/foo#main",
            &|commit| commit == "abcdef1234567890abcdef1234567890abcdef12",
        )
        .unwrap();
    }

    #[test]
    fn confirm_convert_sync_refuses_a_branch_mismatch() {
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_meta",
                &convert_meta_body("https://example.com/foo#main"),
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
                &convert_obsinfo_body("abcdef1234567890abcdef1234567890abcdef12", Some("other")),
            );
        let obs = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let err = confirm_convert_sync(
            &obs,
            "home:alice",
            "foo",
            "main",
            "abcdef1234567890abcdef1234567890abcdef12",
            "abcdef1234567890abcdef1234567890abcdef12",
            "https://example.com/foo#main",
            &|commit| commit == "abcdef1234567890abcdef1234567890abcdef12",
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
        assert!(
            err.to_string()
                .contains("tracks branch other instead of main"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn confirm_convert_sync_refuses_a_missing_scmsync_record() {
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_meta",
                &convert_meta_body("https://example.com/foo#main"),
            )
            .with_get_error(
                "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
                ErrorKind::NotFound,
            );
        let obs = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let err = confirm_convert_sync(
            &obs,
            "home:alice",
            "foo",
            "main",
            "abcdef1234567890abcdef1234567890abcdef12",
            "abcdef1234567890abcdef1234567890abcdef12",
            "https://example.com/foo#main",
            &|commit| commit == "abcdef1234567890abcdef1234567890abcdef12",
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
        assert!(
            err.to_string().contains("no longer reports a scmsync URL"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn confirm_convert_sync_accepts_a_branch_tracking_obsinfo_without_a_trackingbranch_line() {
        // The plain `url#branch` shape: the backend writes
        // `revision: main` and no `trackingbranch:` line, so the
        // revision names the tracked branch.
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_meta",
                &convert_meta_body("https://example.com/foo#main"),
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
                &convert_obsinfo_body("abcdef1234567890abcdef1234567890abcdef12", None),
            );
        let obs = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        confirm_convert_sync(
            &obs,
            "home:alice",
            "foo",
            "main",
            "abcdef1234567890abcdef1234567890abcdef12",
            "abcdef1234567890abcdef1234567890abcdef12",
            "https://example.com/foo#main",
            &|commit| commit == "abcdef1234567890abcdef1234567890abcdef12",
        )
        .unwrap();
    }

    #[test]
    fn confirm_convert_sync_refuses_a_revision_branch_mismatch() {
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_meta",
                &convert_meta_body("https://example.com/foo#other"),
            ).with_get(
            "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
            "mtime: 1\ncommit: abcdef1234567890abcdef1234567890abcdef12\nurl: https://example.com/foo\nrevision: other\n",
        );
        let obs = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let err = confirm_convert_sync(
            &obs,
            "home:alice",
            "foo",
            "main",
            "abcdef1234567890abcdef1234567890abcdef12",
            "abcdef1234567890abcdef1234567890abcdef12",
            "https://example.com/foo#other",
            &|commit| commit == "abcdef1234567890abcdef1234567890abcdef12",
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
        assert!(
            err.to_string()
                .contains("tracks branch other instead of main"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn confirm_convert_sync_accepts_a_pinned_revision_without_a_trackingbranch_line() {
        // A pinned revision with no trackingbranch names no branch,
        // so the branch check is skipped and the commit check — the
        // synced commit is the pushed head — is the proof.
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_meta",
                &convert_meta_body("https://example.com/foo#abcdef1234567890abcdef1234567890abcdef12"),
            ).with_get(
            "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
            "mtime: 1\ncommit: abcdef1234567890abcdef1234567890abcdef12\nurl: https://example.com/foo\nrevision: abcdef1234567890abcdef1234567890abcdef12\n",
        );
        let obs = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        confirm_convert_sync(
            &obs,
            "home:alice",
            "foo",
            "main",
            "abcdef1234567890abcdef1234567890abcdef12",
            "abcdef1234567890abcdef1234567890abcdef12",
            "https://example.com/foo#abcdef1234567890abcdef1234567890abcdef12",
            &|commit| commit == "abcdef1234567890abcdef1234567890abcdef12",
        )
        .unwrap();
    }

    #[test]
    fn confirm_convert_sync_refuses_a_commit_mismatch() {
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_meta",
                &convert_meta_body("https://example.com/foo#main"),
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
                &convert_obsinfo_body("1111111111111111111111111111111111111111", Some("main")),
            );
        let obs = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let err = confirm_convert_sync(
            &obs,
            "home:alice",
            "foo",
            "main",
            "abcdef1234567890abcdef1234567890abcdef12",
            "abcdef1234567890abcdef1234567890abcdef12",
            "https://example.com/foo#main",
            &|commit| commit == "abcdef1234567890abcdef1234567890abcdef12",
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
        assert!(
            err.to_string().contains("neither the pushed head"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn confirm_convert_sync_accepts_a_descendant_synced_commit() {
        // A newer commit can land between the poll breaking and
        // this re-read: the confirm applies the poll's currency
        // check, so a descendant of the pushed head passes.
        let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let newer = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_meta",
                &convert_meta_body("https://example.com/foo#main"),
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
                &convert_obsinfo_body(newer, Some("main")),
            );
        let obs = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        confirm_convert_sync(
            &obs,
            "home:alice",
            "foo",
            "main",
            newer,
            head,
            "https://example.com/foo#main",
            &|commit| commit == head || commit == newer,
        )
        .unwrap();
    }

    #[test]
    fn confirm_convert_sync_refuses_a_non_sha_synced_commit() {
        // The re-read commit is server data: a branch name must
        // never be accepted, even by a permissive currency check —
        // the SHA gate, not the check, rejects it.
        let head = "abcdef1234567890abcdef1234567890abcdef12";
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_meta",
                &convert_meta_body("https://example.com/foo#main"),
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
                &convert_obsinfo_body("main", Some("main")),
            );
        let obs = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let err = confirm_convert_sync(
            &obs,
            "home:alice",
            "foo",
            "main",
            head,
            head,
            "https://example.com/foo#main",
            &|_| true,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
        assert!(
            err.to_string().contains("malformed synced commit"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn confirm_convert_sync_refuses_a_different_wired_repo() {
        // Two converts of one package pass the pre-wire re-check
        // together and the second wire overwrites the first: the
        // convert whose repo is not the wired one must fail here,
        // naming the wired repo, instead of reporting success.
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_meta",
                &convert_meta_body("https://example.com/foo#main"),
            ).with_get(
            "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
            "mtime: 1\ncommit: abcdef1234567890abcdef1234567890abcdef12\nurl: https://example.com/other\nrevision: main\n",
        );
        let obs = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let err = confirm_convert_sync(
            &obs,
            "home:alice",
            "foo",
            "main",
            "abcdef1234567890abcdef1234567890abcdef12",
            "abcdef1234567890abcdef1234567890abcdef12",
            "https://example.com/foo#main",
            &|commit| commit == "abcdef1234567890abcdef1234567890abcdef12",
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string()
                .contains("became git-backed while converting"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains("https://example.com/other#main"),
            "the refusal must name the wired repo; error: {err}"
        );
    }

    #[test]
    fn confirm_convert_sync_refuses_a_different_wired_branch() {
        // The URL check runs before the branch check: a re-read
        // URL naming another branch is a different wire, not a
        // branch mismatch on this convert's wire.
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_meta",
                &convert_meta_body("https://example.com/foo#main"),
            ).with_get(
            "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
            "mtime: 1\ncommit: abcdef1234567890abcdef1234567890abcdef12\nurl: https://example.com/foo\nrevision: other\n",
        );
        let obs = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let err = confirm_convert_sync(
            &obs,
            "home:alice",
            "foo",
            "main",
            "abcdef1234567890abcdef1234567890abcdef12",
            "abcdef1234567890abcdef1234567890abcdef12",
            "https://example.com/foo#main",
            &|commit| commit == "abcdef1234567890abcdef1234567890abcdef12",
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string()
                .contains("became git-backed while converting"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains("https://example.com/foo#other"),
            "the refusal must name the wired URL; error: {err}"
        );
    }

    #[test]
    fn confirm_convert_sync_reads_the_obsinfo_once() {
        // The URL and the commit come from one obsinfo snapshot:
        // a second GET would let a winner's wire land between
        // the URL check and the commit check, so the loser passes
        // the URL against its own repo and the commit against its
        // still-synced commit.
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_meta",
                &convert_meta_body("https://example.com/foo#main"),
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
                &convert_obsinfo_body("abcdef1234567890abcdef1234567890abcdef12", Some("main")),
            );
        let obs = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        confirm_convert_sync(
            &obs,
            "home:alice",
            "foo",
            "main",
            "abcdef1234567890abcdef1234567890abcdef12",
            "abcdef1234567890abcdef1234567890abcdef12",
            "https://example.com/foo#main",
            &|commit| commit == "abcdef1234567890abcdef1234567890abcdef12",
        )
        .unwrap();
        assert_eq!(
            http.get_calls()
                .iter()
                .filter(|(url, _)| {
                    url == "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo"
                })
                .count(),
            1,
            "the confirm must read the obsinfo once"
        );
    }

    #[test]
    fn confirm_convert_sync_mismatch_names_the_pushed_head() {
        // The poll broke on a descendant H2 of the pushed head
        // H1, and the re-read commit is unrelated: the mismatch
        // must name H1 as the pushed head, not H2 — H2 is the
        // synced head the poll broke on, not the pushed head.
        let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let newer = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let unrelated = "1111111111111111111111111111111111111111";
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_meta",
                &convert_meta_body("https://example.com/foo#main"),
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
                &convert_obsinfo_body(unrelated, Some("main")),
            );
        let obs = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let err = confirm_convert_sync(
            &obs,
            "home:alice",
            "foo",
            "main",
            newer,
            head,
            "https://example.com/foo#main",
            &|commit| commit == head || commit == newer,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
        assert!(
            err.to_string()
                .contains("neither the pushed head aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            "unexpected error: {err}"
        );
        assert!(
            !err.to_string()
                .contains("neither the pushed head bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            "the message must not call the synced head the pushed head; error: {err}"
        );
    }

    #[test]
    fn confirm_convert_sync_refuses_when_the_meta_wire_names_another_repo() {
        // The backend rewrites `_scmsync.obsinfo` on every sync, so
        // two racing converts each confirm against the snapshot
        // naming their own repo: the obsinfo check passes for both.
        // The meta `<scmsync>` is the durable wire record — the
        // last wire wins there — so a meta naming another repo is
        // the proof this convert lost, whatever the last sync wrote.
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_meta",
                &convert_meta_body("https://example.com/other#main"),
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
                &convert_obsinfo_body("abcdef1234567890abcdef1234567890abcdef12", Some("main")),
            );
        let obs = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let err = confirm_convert_sync(
            &obs,
            "home:alice",
            "foo",
            "main",
            "abcdef1234567890abcdef1234567890abcdef12",
            "abcdef1234567890abcdef1234567890abcdef12",
            "https://example.com/foo#main",
            &|commit| commit == "abcdef1234567890abcdef1234567890abcdef12",
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string()
                .contains("became git-backed while converting"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains("https://example.com/other#main"),
            "the refusal must name the wired repo; error: {err}"
        );
    }

    #[test]
    fn confirm_convert_sync_accepts_a_meta_without_a_scmsync() {
        // A meta without a `<scmsync>` element is not a wire to
        // another repo: the obsinfo checks below still decide, so a
        // sync record naming this convert's repo confirms.
        let http = FakeHttp::new()
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_meta",
                "<package name=\"foo\" project=\"home:alice\"><title>Foo</title></package>",
            )
            .with_get(
                "https://api.opensuse.org/source/home:alice/foo/_scmsync.obsinfo",
                &convert_obsinfo_body("abcdef1234567890abcdef1234567890abcdef12", Some("main")),
            );
        let obs = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        confirm_convert_sync(
            &obs,
            "home:alice",
            "foo",
            "main",
            "abcdef1234567890abcdef1234567890abcdef12",
            "abcdef1234567890abcdef1234567890abcdef12",
            "https://example.com/foo#main",
            &|commit| commit == "abcdef1234567890abcdef1234567890abcdef12",
        )
        .unwrap();
    }
}
