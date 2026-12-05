//! `maintenance` — the maintenance command group: the maintained-instances
//! listing, maintenance branching, and maintenance submission. The
//! listing and branching are thin over `ObsClient`; submission files
//! through the unified pull-request surface (`PullRequestClient`),
//! so one operation files an OBS maintenance incident or a Gitea
//! pull request against a maintained branch.
//!
//! The group is the CLI surface for `src/obs/maintenance.rs` and,
//! for submission, the unified surface in `src/pull_request.rs`.
//! Every leaf returns `(payload, text)` — the JSON payload and a human
//! rendering of the same data — per the #51/#52 design: text stays
//! opt-in via `--format text`, stdout carries only the result payload,
//! and nothing here touches raw XML (typed values only).
//!
//! Coordinate header (design rule 1):
//! every text rendering opens with one header line echoing the query
//! coordinates (`package: <package>`). The live branch result already
//! opens with `package:`; the instances table gains it above the
//! table, and the dry-run branch text gains it above `dry_run:` and
//! the plan. The empty instances line (`no maintained instances for
//! <package>`) already names the package, so it carries the
//! coordinate itself and gains no second line.
//!
//! Credentials in dry-run: this group fails fast on a half-configured
//! credential pair before any work, in dry-run too — a dry run that
//! cannot be performed live is not a useful preview. An unconfigured
//! pair resolves to `None` and the operations fail closed themselves
//! when they need credentials. How the other groups handle a
//! half-configured pair is stated in `docs/cli.md`.

use crate::debug::Debug;
use crate::error::{ErrorKind, GeectlError};
use crate::gitea::{
    parse_gitea_repo, GiteaMaintenanceBranchOptions, GiteaMaintenanceBranchResult, PrCreateOptions,
};
use crate::http::{HttpClient, Timeout, UreqClient};
use crate::obs::{
    DryRun, MaintainedInstance, MaintenanceBranchOptions, MaintenanceBranchResult,
    MaintenanceIncidentPayload, ObsClient,
};
use crate::pull_request::{MaintenanceTarget, PullRequestBackend, PullRequestClient, Submitted};
use clap::{Args, Subcommand};
use serde_json::{json, Value};

/// The `maintenance` subcommands. Names are the library operation names
/// in kebab-case, grouped under the top-level noun.
#[derive(Debug, Subcommand)]
pub enum MaintenanceCommand {
    /// List the maintained instances of a package: the projects carrying
    /// the OBS:Maintained attribute that the package exists in, with
    /// where a branch would land. Read-only; requires OBS credentials.
    MaintainedInstances(InstancesArgs),
    /// Branch a maintained package into its maintenance branch project
    /// and report where it landed. A mutation: dry-run is the default
    /// (only the plan is printed); the global `--live` performs the
    /// branch.
    MaintenanceBranch(BranchArgs),
    /// File a maintenance update on the named forge: an OBS
    /// maintenance incident or a Gitea pull request against a
    /// maintained branch. One operation for both forges, through
    /// the unified pull-request surface: the caller names the
    /// forge with `--backend`, and the returned handle records
    /// where it landed. A mutation: dry-run is the default (only
    /// the plan is printed); the global `--live` files it.
    Submit(SubmitArgs),
}

/// Arguments for `maintenance submit`: the OBS arm's flags and
/// the Gitea arm's flags in one set, each arm taking its own.
/// `--backend` names the forge explicitly (`obs` or `gitea`);
/// the other arm's flags are refused when set. Required flags
/// are enforced per arm, after the backend is known.
#[derive(Debug, Args)]
pub struct SubmitArgs {
    /// Which forge the maintenance update files on: `obs` for a
    /// maintenance incident, `gitea` for a pull request against a
    /// maintained branch.
    #[arg(long)]
    backend: String,
    /// The project the maintenance update comes from. OBS only;
    /// required there.
    #[arg(long)]
    source_project: Option<String>,
    /// A package in the source project. Repeatable: one action per
    /// package; at least one is required. OBS only; required there.
    #[arg(long)]
    source_package: Vec<String>,
    /// The maintenance project the incident goes to. OBS only;
    /// required there.
    #[arg(long)]
    target_project: Option<String>,
    /// The release project the update releases into. OBS only.
    /// When omitted, the server resolves it from the maintenance
    /// project.
    #[arg(long)]
    release_project: Option<String>,
    /// The incident description. OBS only; required there. Values
    /// starting with `-` are taken literally: a description may
    /// open with a `- ` bullet.
    #[arg(long, allow_hyphen_values = true)]
    description: Option<String>,
    /// Delete the source branch when the incident is accepted.
    /// OBS only; by default the branch survives the incident.
    #[arg(long)]
    with_cleanup: bool,
    /// The repo to open the pull request in (`owner/repo`).
    /// Gitea only; required there.
    #[arg(long)]
    repo: Option<String>,
    /// The branch the change comes from. Gitea only; required
    /// there.
    #[arg(long)]
    head: Option<String>,
    /// The branch the pull request targets. Gitea only; required
    /// there.
    #[arg(long)]
    base: Option<String>,
    /// The pull request title. Gitea only; required there. Values
    /// starting with `-` are taken literally.
    #[arg(long, allow_hyphen_values = true)]
    title: Option<String>,
    /// The pull request body. Gitea only.
    #[arg(long, allow_hyphen_values = true)]
    body: Option<String>,
    /// Open the pull request as a draft. Gitea only.
    #[arg(long)]
    draft: bool,
}

/// Arguments for `maintenance maintained-instances`.
#[derive(Debug, Args)]
pub struct InstancesArgs {
    /// The package whose maintained instances to list.
    #[arg(long)]
    package: String,
    /// The attribute marking a project as maintaining the package
    /// (`NAMESPACE:NAME`, default `OBS:Maintained`).
    #[arg(long)]
    attribute: Option<String>,
    /// The attribute pointing a project at its update project
    /// (`NAMESPACE:NAME`, default `OBS:UpdateProject`).
    #[arg(long)]
    update_project_attribute: Option<String>,
}

/// Arguments for `maintenance maintenance-branch`.
#[derive(Debug, Args)]
pub struct BranchArgs {
    /// The package to branch into its maintenance branch project.
    #[arg(long)]
    package: String,
    /// Which forge the maintenance branch sets up on: `obs` for
    /// the server-side branch into the maintenance branch project,
    /// `gitea` for the git-backed setup (fork the pool repo, create
    /// the maintenance branch package tracking the fork). Default
    /// `obs`: the Gitea arm is opt-in.
    #[arg(long, default_value = "obs")]
    backend: String,
    /// The Leap release the Gitea arm sets the branch up for
    /// (`leap-16.0`, `leap-16.1`, or a codestream branch). Gitea
    /// only; required there. The pool repo and the maintained branch
    /// come from the release, not from the caller.
    #[arg(long)]
    release: Option<String>,
    /// The attribute marking a project as maintaining the package
    /// (`NAMESPACE:NAME`, default `OBS:Maintained`). OBS only.
    #[arg(long)]
    attribute: Option<String>,
    /// The attribute pointing a project at its update project
    /// (`NAMESPACE:NAME`, default `OBS:UpdateProject`). OBS only.
    #[arg(long)]
    update_project_attribute: Option<String>,
    /// Override the server-derived branch project
    /// (`home:<user>:branches:OBS_Maintained:<package>`).
    #[arg(long)]
    target_project: Option<String>,
    /// Print the version of the maintained package (osc
    /// `mbranch --version`): one line per maintained instance
    /// with the version from its source revision. A read-only
    /// form: nothing is branched, and it cannot be combined with
    /// `--live`. OBS only.
    #[arg(long)]
    version: bool,
}

/// Run a `maintenance` subcommand: returns `(payload, text)` — the JSON
/// payload and its human rendering. The caller selects by `--format`;
/// both arms carry the same data. `live` is the global `--live` flag:
/// without it every mutation is a dry run.
pub fn run(
    command: MaintenanceCommand,
    debug: &Debug,
    live: bool,
    instance: Option<&str>,
) -> Result<(Value, String), GeectlError> {
    match command {
        MaintenanceCommand::MaintainedInstances(args) => {
            maintained_instances(args, debug, instance)
        }
        MaintenanceCommand::MaintenanceBranch(args) => {
            maintenance_branch(args, debug, live, instance)
        }
        MaintenanceCommand::Submit(args) => submit(args, debug, live, instance),
    }
}

/// The branch options for a command: the library defaults, overridden
/// by whichever flags were passed.
fn branch_options(
    attribute: Option<&str>,
    update_project_attribute: Option<&str>,
    target_project: Option<&str>,
) -> Result<MaintenanceBranchOptions, GeectlError> {
    let mut options = MaintenanceBranchOptions::new();
    if let Some(attribute) = attribute {
        options = options.with_attribute(attribute)?;
    }
    if let Some(attribute) = update_project_attribute {
        options = options.with_update_project_attribute(attribute)?;
    }
    if let Some(target) = target_project {
        options = options.with_target_project(target)?;
    }
    Ok(options)
}

/// The dry-run mode for a branch command: live only when the global
/// `--live` was passed. Dry-run is the default for mutations; live
/// mode must be asked for explicitly. The debug sink is attached so
/// the DryRun-guard decision line reaches the `--debug` channel.
fn dry_run_for(live: bool, debug: &Debug) -> DryRun {
    DryRun::new(!live).with_debug(debug.clone())
}

/// An `ObsClient` for the effective OBS base (config file / env /
/// default) with the environment OBS credentials for that URL,
/// reporting on the debug channel. Credentials resolve to `None`
/// when unconfigured; the operations fail closed themselves when
/// they need them. A half-configured pair fails fast here, even in
/// dry-run (see the module docs). Credentials resolve through the
/// shared absent-vs-misconfigured gate
/// (`cli_arms::resolve_obs_for_plan`): when `plan` is set — the
/// dry-run branch, whose plan discards the credentials — a run with
/// nothing configured for any scope at all resolves to `None`. The
/// instances listing never plans, so it always resolves strictly:
/// the listing needs credentials to read.
fn obs_client<'a>(
    http: &'a dyn HttpClient,
    debug: &Debug,
    plan: bool,
    instance: Option<&str>,
) -> Result<ObsClient<'a>, GeectlError> {
    let (obs_url, credentials) = crate::cli_arms::resolve_obs_for_plan(plan, instance)?;

    ObsClient::with_base_and_credentials(http, &obs_url, credentials)
        .map(|client| client.with_debug(debug.clone()))
}

fn maintained_instances(
    args: InstancesArgs,
    debug: &Debug,
    instance: Option<&str>,
) -> Result<(Value, String), GeectlError> {
    let options = branch_options(
        args.attribute.as_deref(),
        args.update_project_attribute.as_deref(),
        None,
    )?;
    let http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
    let client = obs_client(&http, debug, false, instance)?;
    let instances = client.maintained_instances(&args.package, &options)?;
    let payload = json!({
        "package": args.package,
        "instances": instances.iter().map(instance_json).collect::<Vec<_>>(),
    });
    let text = render_instances_text(&args.package, &instances);
    Ok((payload, text))
}

/// One maintained instance as JSON. A missing devel project/package
/// is `null`, never omitted: the text table renders it as `-`.
fn instance_json(instance: &MaintainedInstance) -> Value {
    json!({
        "source_project": instance.source_project,
        "source_package": instance.source_package,
        "devel_project": instance.devel_project,
        "devel_package": instance.devel_package,
        "target_project": instance.target_project,
        "target_package": instance.target_package,
    })
}

/// Render the instances as a table: one header row, space-aligned
/// columns, no borders. An empty listing prints an explicit line,
/// never empty output.
fn render_instances_text(package: &str, instances: &[MaintainedInstance]) -> String {
    if instances.is_empty() {
        return format!("no maintained instances for {package}");
    }
    let rows: Vec<[String; 6]> = instances
        .iter()
        .map(|instance| {
            [
                instance.source_project.clone(),
                instance.source_package.clone(),
                instance
                    .devel_project
                    .clone()
                    .unwrap_or_else(|| "-".to_string()),
                instance
                    .devel_package
                    .clone()
                    .unwrap_or_else(|| "-".to_string()),
                instance.target_project.clone(),
                instance.target_package.clone(),
            ]
        })
        .collect();
    let table = render_table(
        [
            "SOURCE_PROJECT",
            "SOURCE_PACKAGE",
            "DEVEL_PROJECT",
            "DEVEL_PACKAGE",
            "TARGET_PROJECT",
            "TARGET_PACKAGE",
        ],
        &rows,
    );
    format!("package: {package}\n{table}")
}

/// Render a header row plus one row per item, columns space-aligned to
/// the widest value in the printed set. No truncation: a long value
/// makes a wide line, and the JSON payload remains the complete
/// record. No trailing spaces: the last column is never padded.
fn render_table<const N: usize>(header: [&str; N], rows: &[[String; N]]) -> String {
    let mut widths: [usize; N] = header.map(|h| h.chars().count());
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }
    let mut lines = vec![render_row(&header.map(str::to_string), &widths)];
    for row in rows {
        lines.push(render_row(row, &widths));
    }
    lines.join("\n")
}

fn render_row<const N: usize>(cells: &[String; N], widths: &[usize; N]) -> String {
    let joined = cells
        .iter()
        .enumerate()
        .map(|(i, cell)| format!("{:<width$}", cell, width = widths[i]))
        .collect::<Vec<_>>()
        .join(" ");
    joined.trim_end().to_string()
}

/// The `maintenance maintenance-branch` backend: the OBS arm
/// branches server-side, the Gitea arm forks the pool repo and
/// creates the maintenance branch package tracking the fork.
#[derive(Debug)]
enum BranchBackend {
    Obs,
    Gitea { release: String },
}

/// Build the branch backend from the branch flags: the backend
/// names the forge explicitly, and the required flags are enforced
/// per arm, after the backend is known. The other arm's flags are
/// refused when set: a `--backend obs` branch with `--release`
/// names no forge, and the refusal names the flag. Runs before any
/// credential resolution, so an invalid flag fails as InvalidInput
/// without credentials and without a network read.
fn branch_backend(args: &BranchArgs) -> Result<BranchBackend, GeectlError> {
    let backend: PullRequestBackend = args.backend.parse().map_err(|_| {
        GeectlError::new(
            ErrorKind::InvalidInput,
            format!(
                "unknown maintenance backend: {:?} (expected \"obs\" or \"gitea\")",
                args.backend
            ),
        )
    })?;
    match backend {
        PullRequestBackend::Obs => {
            if args.release.is_some() {
                return Err(GeectlError::new(
                    ErrorKind::UnsupportedFlagForBackend,
                    "--release does not apply to an OBS maintenance branch: it belongs to a Gitea maintenance branch",
                ));
            }
            Ok(BranchBackend::Obs)
        }
        PullRequestBackend::Gitea => {
            if args.attribute.is_some() {
                return Err(GeectlError::new(
                    ErrorKind::UnsupportedFlagForBackend,
                    "--attribute does not apply to a Gitea maintenance branch: it belongs to an OBS maintenance branch",
                ));
            }
            if args.update_project_attribute.is_some() {
                return Err(GeectlError::new(
                    ErrorKind::UnsupportedFlagForBackend,
                    "--update-project-attribute does not apply to a Gitea maintenance branch: it belongs to an OBS maintenance branch",
                ));
            }
            if args.version {
                return Err(GeectlError::new(
                    ErrorKind::UnsupportedFlagForBackend,
                    "--version does not apply to a Gitea maintenance branch: it belongs to an OBS maintenance branch",
                ));
            }
            let release = required_flag(
                &args.release,
                "--release",
                "set up a Gitea maintenance branch",
            )?;
            Ok(BranchBackend::Gitea {
                release: release.to_string(),
            })
        }
    }
}

/// Refuse `--version` with `--live`: the version form only
/// prints the version of the maintained package and never
/// branches, so a live run would branch while the flag asks for
/// a read.
fn refuse_version_with_live(version: bool, live: bool) -> Result<(), GeectlError> {
    if version && live {
        return Err(GeectlError::new(
            ErrorKind::InvalidInput,
            "--version only prints the version of the maintained package and does not branch; it cannot be combined with --live",
        ));
    }
    Ok(())
}

fn maintenance_branch(
    args: BranchArgs,
    debug: &Debug,
    live: bool,
    instance: Option<&str>,
) -> Result<(Value, String), GeectlError> {
    let backend = branch_backend(&args)?;
    refuse_version_with_live(args.version, live)?;
    let dry_run = dry_run_for(live, debug);
    let http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
    match backend {
        BranchBackend::Obs => maintenance_branch_obs(args, debug, live, instance, &http, &dry_run),
        BranchBackend::Gitea { release } => {
            maintenance_branch_gitea(args, debug, live, instance, &http, &dry_run, &release)
        }
    }
}

/// The OBS arm of `maintenance maintenance-branch`: branch the
/// maintained package into its maintenance branch project.
fn maintenance_branch_obs(
    args: BranchArgs,
    debug: &Debug,
    live: bool,
    instance: Option<&str>,
    http: &dyn HttpClient,
    dry_run: &DryRun,
) -> Result<(Value, String), GeectlError> {
    if args.version {
        return maintenance_branch_version(args, debug, instance, http);
    }
    let options = branch_options(
        args.attribute.as_deref(),
        args.update_project_attribute.as_deref(),
        args.target_project.as_deref(),
    )?;
    let client = obs_client(http, debug, !live, instance)?;
    match client.maintenance_branch(&args.package, &options, dry_run)? {
        // Dry-run: the guard returned None and recorded the plan —
        // the plan is the payload.
        None => {
            let plan = dry_run.plan();
            let payload = json!({
                "package": args.package,
                "backend": "obs",
                "dry_run": true,
                "plan": plan,
            });
            Ok((payload, render_dry_run_text(&args.package, &plan)))
        }
        Some(result) => {
            let payload = branch_result_json(&args.package, &result);
            let text = render_branch_result_text(&args.package, &result);
            Ok((payload, text))
        }
    }
}

/// The `--version` form of `maintenance maintenance-branch`:
/// the maintained instances with the version of each, from the
/// source revision of the instance's own project/package — the
/// read `osc mbranch --version` makes in its dry-run listing.
/// Read-only: nothing is branched.
fn maintenance_branch_version(
    args: BranchArgs,
    debug: &Debug,
    instance: Option<&str>,
    http: &dyn HttpClient,
) -> Result<(Value, String), GeectlError> {
    let options = branch_options(
        args.attribute.as_deref(),
        args.update_project_attribute.as_deref(),
        args.target_project.as_deref(),
    )?;
    let client = obs_client(http, debug, false, instance)?;
    let instances = client.maintained_instances(&args.package, &options)?;
    let mut versions = Vec::with_capacity(instances.len());
    for instance in &instances {
        versions.push(client.source_version(&instance.source_project, &instance.source_package)?);
    }
    let payload = json!({
        "package": args.package,
        "backend": "obs",
        "version": true,
        "instances": instances
            .iter()
            .zip(versions.iter())
            .map(|(instance, version)| instance_version_json(instance, version.as_deref()))
            .collect::<Vec<_>>(),
    });
    let text = render_versions_text(&args.package, &instances, &versions);
    Ok((payload, text))
}

/// One maintained instance with its version as JSON: the
/// `maintained-instances` record plus the version from the
/// instance's source revision (`null` when the server reports
/// none).
fn instance_version_json(instance: &MaintainedInstance, version: Option<&str>) -> Value {
    let mut record = instance_json(instance);
    record["version"] = version.map(Value::from).unwrap_or(Value::Null);
    record
}

/// Render the versions as one line per instance,
/// `project/package (version: X)` — osc's dry-run listing
/// lines, with `unknown` where the server reports no version.
/// An empty listing prints an explicit line, never empty output.
fn render_versions_text(
    package: &str,
    instances: &[MaintainedInstance],
    versions: &[Option<String>],
) -> String {
    if instances.is_empty() {
        return format!("no maintained instances for {package}");
    }
    instances
        .iter()
        .zip(versions.iter())
        .map(|(instance, version)| {
            format!(
                "{}/{} (version: {})",
                instance.source_project,
                instance.source_package,
                version.as_deref().unwrap_or("unknown")
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The Gitea arm of `maintenance maintenance-branch`: fork the
/// pool repo for the release and create the maintenance branch
/// package tracking the fork. Only the selected arm's clients are
/// built: the OBS arm's attribute options are never read here.
fn maintenance_branch_gitea(
    args: BranchArgs,
    debug: &Debug,
    live: bool,
    instance: Option<&str>,
    http: &dyn HttpClient,
    dry_run: &DryRun,
    release: &str,
) -> Result<(Value, String), GeectlError> {
    let options = GiteaMaintenanceBranchOptions {
        target_project: args.target_project.clone(),
    };
    let obs = obs_client(http, debug, !live, instance)?;
    let gitea = crate::cli_gitea::gitea_client(http, debug, instance, live)?;
    match gitea.maintenance_branch(&obs, &args.package, release, &options, dry_run)? {
        // Dry-run: the guard returned None and recorded the plan —
        // the plan is the payload.
        None => {
            let plan = dry_run.plan();
            let payload = json!({
                "package": args.package,
                "backend": "gitea",
                "dry_run": true,
                "plan": plan,
            });
            Ok((payload, render_dry_run_text(&args.package, &plan)))
        }
        Some(result) => {
            let payload = gitea_branch_result_json(&args.package, &result);
            let text = render_gitea_branch_result_text(&args.package, &result);
            Ok((payload, text))
        }
    }
}

/// Build the maintenance target from the submit flags: the
/// backend names the forge explicitly, and the required flags are
/// enforced per arm, after the backend is known. The other arm's
/// flags are refused when set: a `--backend obs` filing with
/// `--repo` names no forge, and the refusal names the flag.
fn submit_target(args: &SubmitArgs) -> Result<MaintenanceTarget, GeectlError> {
    let backend = args.backend.parse::<PullRequestBackend>()?;
    match backend {
        PullRequestBackend::Obs => {
            refuse_other_arm_flags(args, backend)?;
            let source_project = required_flag(
                &args.source_project,
                "--source-project",
                "file an OBS maintenance incident",
            )?;
            if args.source_package.is_empty() {
                return Err(GeectlError::new(
                    ErrorKind::InvalidInput,
                    "--source-package is required to file an OBS maintenance incident",
                ));
            }
            let source_packages: Vec<&str> =
                args.source_package.iter().map(String::as_str).collect();
            let target_project = required_flag(
                &args.target_project,
                "--target-project",
                "file an OBS maintenance incident",
            )?;
            let description = required_flag(
                &args.description,
                "--description",
                "file an OBS maintenance incident",
            )?;
            let mut payload = MaintenanceIncidentPayload::new(
                source_project,
                &source_packages,
                target_project,
                description,
            )?;
            if let Some(release_project) = &args.release_project {
                payload = payload.with_release_project(release_project)?;
            }
            if args.with_cleanup {
                payload = payload.with_cleanup()?;
            }
            Ok(MaintenanceTarget::Obs(payload))
        }
        PullRequestBackend::Gitea => {
            refuse_other_arm_flags(args, backend)?;
            let repo = required_flag(&args.repo, "--repo", "open a Gitea pull request")?;
            let (owner, repo) = parse_gitea_repo(repo)?;
            let head = required_flag(&args.head, "--head", "open a Gitea pull request")?;
            let base = required_flag(&args.base, "--base", "open a Gitea pull request")?;
            let title = required_flag(&args.title, "--title", "open a Gitea pull request")?;
            // A qualified head reports the shape here, like the
            // pull-request submit path does — a bare head stays
            // legal, resolved against the base repo by Gitea.
            if head.contains(':') {
                crate::pull_request::split_flags_head(head)?;
            }
            let mut options = PrCreateOptions::new(head, base, title)?;
            options.body = args.body.clone();
            options.draft = args.draft;
            Ok(MaintenanceTarget::Gitea {
                owner,
                repo,
                options,
            })
        }
    }
}

/// A required flag, by name: the value, or an InvalidInput naming
/// the flag and what it is required for.
fn required_flag<'a>(
    value: &'a Option<String>,
    flag: &str,
    what: &str,
) -> Result<&'a str, GeectlError> {
    value.as_deref().ok_or_else(|| {
        GeectlError::new(
            ErrorKind::InvalidInput,
            format!("{flag} is required to {what}"),
        )
    })
}

/// Refuse the other arm's flags when set: a filing names one
/// forge, and a flag from the other arm names no forge. The
/// refusal names the first such flag, in flag order, as
/// [`ErrorKind::UnsupportedFlagForBackend`]: the flag belongs to
/// the other backend, so the caller drops it or scopes the call
/// to that backend — not a malformed value, which stays
/// [`ErrorKind::InvalidInput`].
fn refuse_other_arm_flags(
    args: &SubmitArgs,
    backend: PullRequestBackend,
) -> Result<(), GeectlError> {
    let (set, kind, other) = match backend {
        PullRequestBackend::Obs => {
            let mut set = Vec::new();
            if args.repo.is_some() {
                set.push("--repo");
            }
            if args.head.is_some() {
                set.push("--head");
            }
            if args.base.is_some() {
                set.push("--base");
            }
            if args.title.is_some() {
                set.push("--title");
            }
            if args.body.is_some() {
                set.push("--body");
            }
            if args.draft {
                set.push("--draft");
            }
            (set, "an OBS", "a Gitea pull request")
        }
        PullRequestBackend::Gitea => {
            let mut set = Vec::new();
            if args.source_project.is_some() {
                set.push("--source-project");
            }
            if !args.source_package.is_empty() {
                set.push("--source-package");
            }
            if args.target_project.is_some() {
                set.push("--target-project");
            }
            if args.release_project.is_some() {
                set.push("--release-project");
            }
            if args.description.is_some() {
                set.push("--description");
            }
            if args.with_cleanup {
                set.push("--with-cleanup");
            }
            (set, "a Gitea", "an OBS maintenance incident")
        }
    };
    if let Some(flag) = set.first() {
        return Err(GeectlError::new(
            ErrorKind::UnsupportedFlagForBackend,
            format!(
                "{flag} does not apply to {kind} maintenance submission: it belongs to {other}"
            ),
        ));
    }
    Ok(())
}

/// File a maintenance update on the named forge through the
/// unified pull-request surface. The target is built and
/// validated before any credential resolution, so an invalid
/// flag fails as InvalidInput without credentials and without
/// a network read. Only the selected arm's client is built:
/// the other arm's credentials are never resolved. A mutation:
/// dry-run is the default (only the plan is printed); the
/// global `--live` files it.
fn submit(
    args: SubmitArgs,
    debug: &Debug,
    live: bool,
    instance: Option<&str>,
) -> Result<(Value, String), GeectlError> {
    let dry_run = dry_run_for(live, debug);
    let target = submit_target(&args)?;
    let http = UreqClient::new(Timeout::default())?.with_debug(debug.clone());
    let submitted = match target {
        MaintenanceTarget::Obs(_) => {
            let client = obs_client(&http, debug, !live, instance)?;
            let client = PullRequestClient::new(Some(&client), None).with_debug(debug.clone());
            client.submit_maintenance(&target, &dry_run)?
        }
        MaintenanceTarget::Gitea { .. } => {
            let client = crate::cli_gitea::gitea_client(&http, debug, instance, live)?;
            let client = PullRequestClient::new(None, Some(&client)).with_debug(debug.clone());
            client.submit_maintenance(&target, &dry_run)?
        }
    };
    let payload = submit_payload(&submitted, &dry_run)?;
    let text = submit_text(&target, &submitted, &dry_run);
    Ok((payload, text))
}

/// The filed JSON for `maintenance submit`: the filed (or
/// would-file) handle, what it superseded, the freshness outcome,
/// and the dry-run plan. The shape mirrors the pull-request
/// group's `submit_payload`, including the `freshness` key (null
/// when the arm has no freshness concept).
fn submit_payload(submitted: &Option<Submitted>, dry_run: &DryRun) -> Result<Value, GeectlError> {
    let mut payload = json!({
        "reference": match submitted {
            Some(submitted) => crate::cli_pull_request::payload_json(&submitted.reference)?,
            None => Value::Null,
        },
        "superseded": match submitted {
            Some(submitted) => {
                let mut items = Vec::new();
                for reference in &submitted.superseded {
                    items.push(crate::cli_pull_request::payload_json(reference)?);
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
    crate::cli_pull_request::add_plan(&mut payload, dry_run);
    Ok(payload)
}

/// The text for a maintenance submit: in dry-run, what would be
/// filed and where; live, the filed handle and what it superseded.
fn submit_text(
    target: &MaintenanceTarget,
    submitted: &Option<Submitted>,
    dry_run: &DryRun,
) -> String {
    if dry_run.enabled() {
        match target {
            MaintenanceTarget::Obs(payload) => format!(
                "dry-run: would file a maintenance incident for {}/{} to {}",
                payload.source_project(),
                payload.source_packages().join(", "),
                payload.target_project()
            ),
            MaintenanceTarget::Gitea {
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
                text
            }
            // Unreachable: the library returns `Some` live, `None`
            // only in dry-run — but the type allows it, so name it
            // rather than panic.
            None => "filed the maintenance update".to_string(),
        }
    }
}

/// A live branch result as JSON. The absent fields of a
/// multi-package branch are `null`, never omitted.
fn branch_result_json(package: &str, result: &MaintenanceBranchResult) -> Value {
    json!({
        "package": package,
        "backend": "obs",
        "dry_run": false,
        "target_project": result.target_project,
        "target_package": result.target_package,
        "source_project": result.source_project,
        "source_package": result.source_package,
    })
}

/// A live Gitea branch result as JSON: the fork, the maintained
/// branch it tracks, and the OBS maintenance branch package.
fn gitea_branch_result_json(package: &str, result: &GiteaMaintenanceBranchResult) -> Value {
    json!({
        "package": package,
        "backend": "gitea",
        "dry_run": false,
        "owner": result.owner,
        "repo": result.repo,
        "branch": result.branch,
        "head": result.head,
        "scmsync": result.scmsync,
        "target_project": result.target_project,
        "target_package": result.target_package,
    })
}

/// Render a live Gitea branch result as `key: value` lines, one
/// fact per line. The package and the live mode come first, so a
/// pasted transcript names what was branched and that it was live;
/// the fork and its scmsync follow, then the OBS package tracking
/// it — the same order as the `branch create` rendering.
fn render_gitea_branch_result_text(package: &str, result: &GiteaMaintenanceBranchResult) -> String {
    [
        format!("package: {package}"),
        "dry_run: false".to_string(),
        format!("fork: {}/{}#{}", result.owner, result.repo, result.branch),
        format!("scmsync: {}", result.scmsync),
        format!("target_project: {}", result.target_project),
        format!("target_package: {}", result.target_package),
    ]
    .join("\n")
}

/// Render a dry-run branch result as text: the coordinate header,
/// the dry-run mode, then the plan verbatim — the same order as the
/// live result (`package:`, `dry_run:`, then the outcome).
fn render_dry_run_text(package: &str, plan: &[String]) -> String {
    let mut lines = vec![format!("package: {package}"), "dry_run: true".to_string()];
    lines.extend(plan.iter().cloned());
    lines.join("\n")
}

/// Render a live branch result as `key: value` lines, one fact per
/// line. The package and the live mode come first, so a pasted
/// transcript names what was branched and that it was live. A field
/// the server did not report has no line: there is no value to render.
fn render_branch_result_text(package: &str, result: &MaintenanceBranchResult) -> String {
    let mut lines = vec![
        format!("package: {package}"),
        "dry_run: false".to_string(),
        format!("target_project: {}", result.target_project),
    ];
    if let Some(package) = &result.target_package {
        lines.push(format!("target_package: {package}"));
    }
    if let Some(project) = &result.source_project {
        lines.push(format!("source_project: {project}"));
    }
    if let Some(package) = &result.source_package {
        lines.push(format!("source_package: {package}"));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pull_request::PullRequestRef;
    use clap::Parser;

    /// The binary's CLI shape for parsing tests only: the
    /// `maintenance` group as it is registered in `main.rs`,
    /// including the global `--live` flag. The group is nested one
    /// level under the top level, exactly as in the real CLI —
    /// `geectl maintenance maintenance-branch …`, never the flat
    /// `geectl maintenance-branch …`.
    #[derive(Debug, Parser)]
    #[command(name = "geectl")]
    struct TestCli {
        /// Actually perform mutations (mirrors the global `--live`
        /// in `main.rs`).
        #[arg(long, global = true)]
        live: bool,
        #[command(subcommand)]
        command: TestCommand,
    }

    /// The top-level commands, reduced to the `maintenance` group.
    #[derive(Debug, Subcommand)]
    enum TestCommand {
        Maintenance {
            #[command(subcommand)]
            command: MaintenanceCommand,
        },
    }

    fn parse(argv: &[&str]) -> TestCli {
        TestCli::parse_from(argv)
    }

    fn maintenance_command(argv: &[&str]) -> MaintenanceCommand {
        match parse(argv).command {
            TestCommand::Maintenance { command } => command,
        }
    }

    fn fixture_instances() -> Vec<MaintainedInstance> {
        vec![
            MaintainedInstance {
                source_project: "openSUSE:Leap:15.6:Update".to_string(),
                source_package: "foo".to_string(),
                devel_project: Some("devel:languages:python".to_string()),
                devel_package: Some("foo".to_string()),
                target_project: "home:alice:branches:OBS_Maintained:foo".to_string(),
                target_package: "foo.openSUSE_Leap_15.6_Update".to_string(),
            },
            MaintainedInstance {
                source_project: "openSUSE:Leap:15.5:Update".to_string(),
                source_package: "foo".to_string(),
                devel_project: None,
                devel_package: None,
                target_project: "home:alice:branches:OBS_Maintained:foo".to_string(),
                target_package: "foo.openSUSE_Leap_15.5_Update".to_string(),
            },
        ]
    }

    #[test]
    fn maintained_instances_parses_package_and_flags() {
        match maintenance_command(&[
            "geectl",
            "maintenance",
            "maintained-instances",
            "--package",
            "foo",
            "--attribute",
            "OBS:Maintained",
            "--update-project-attribute",
            "OBS:UpdateProject",
        ]) {
            MaintenanceCommand::MaintainedInstances(args) => {
                assert_eq!(args.package, "foo");
                assert_eq!(args.attribute.as_deref(), Some("OBS:Maintained"));
                assert_eq!(
                    args.update_project_attribute.as_deref(),
                    Some("OBS:UpdateProject")
                );
            }
            MaintenanceCommand::MaintenanceBranch(_) => panic!("wrong subcommand"),
            MaintenanceCommand::Submit(_) => panic!("wrong subcommand"),
        }
    }

    #[test]
    fn maintenance_branch_parses_package_and_target() {
        match maintenance_command(&[
            "geectl",
            "maintenance",
            "maintenance-branch",
            "--package",
            "foo",
            "--target-project",
            "home:alice:branches:custom",
        ]) {
            MaintenanceCommand::MaintenanceBranch(args) => {
                assert_eq!(args.package, "foo");
                assert_eq!(args.backend, "obs");
                assert_eq!(
                    args.target_project.as_deref(),
                    Some("home:alice:branches:custom")
                );
            }
            MaintenanceCommand::MaintainedInstances(_) => panic!("wrong subcommand"),
            MaintenanceCommand::Submit(_) => panic!("wrong subcommand"),
        }
    }

    #[test]
    fn maintenance_branch_gitea_parses_backend_and_release() {
        match maintenance_command(&[
            "geectl",
            "maintenance",
            "maintenance-branch",
            "--package",
            "foo",
            "--backend",
            "gitea",
            "--release",
            "leap-16.0",
        ]) {
            MaintenanceCommand::MaintenanceBranch(args) => {
                assert_eq!(args.package, "foo");
                assert_eq!(args.backend, "gitea");
                assert_eq!(args.release.as_deref(), Some("leap-16.0"));
            }
            MaintenanceCommand::MaintainedInstances(_) => panic!("wrong subcommand"),
            MaintenanceCommand::Submit(_) => panic!("wrong subcommand"),
        }
    }

    #[test]
    fn maintenance_branch_version_parses() {
        match maintenance_command(&[
            "geectl",
            "maintenance",
            "maintenance-branch",
            "--package",
            "foo",
            "--version",
        ]) {
            MaintenanceCommand::MaintenanceBranch(args) => {
                assert_eq!(args.package, "foo");
                assert!(args.version);
            }
            MaintenanceCommand::MaintainedInstances(_) => panic!("wrong subcommand"),
            MaintenanceCommand::Submit(_) => panic!("wrong subcommand"),
        }
    }

    #[test]
    fn version_with_live_is_refused() {
        let err =
            refuse_version_with_live(true, true).expect_err("--version with --live must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("--version"));
        assert!(refuse_version_with_live(true, false).is_ok());
        assert!(refuse_version_with_live(false, true).is_ok());
    }

    #[test]
    fn versions_text_renders_version_and_unknown() {
        let text = render_versions_text(
            "foo",
            &fixture_instances(),
            &[Some("9.1".to_string()), None],
        );
        assert_eq!(
            text,
            "openSUSE:Leap:15.6:Update/foo (version: 9.1)\nopenSUSE:Leap:15.5:Update/foo (version: unknown)"
        );
        assert_eq!(
            render_versions_text("foo", &[], &[]),
            "no maintained instances for foo"
        );
    }

    #[test]
    fn instance_version_json_carries_the_version() {
        let instances = fixture_instances();
        let record = instance_version_json(&instances[0], Some("9.1"));
        assert_eq!(record["source_project"], "openSUSE:Leap:15.6:Update");
        assert_eq!(record["source_package"], "foo");
        assert_eq!(record["version"], "9.1");
        assert_eq!(
            record["target_project"],
            "home:alice:branches:OBS_Maintained:foo"
        );
        let record = instance_version_json(&instances[1], None);
        assert_eq!(record["version"], Value::Null);
    }

    /// A `BranchArgs` naming a valid OBS branch: each backend
    /// error test varies one field from it.
    fn obs_branch_args() -> BranchArgs {
        BranchArgs {
            package: "foo".to_string(),
            backend: "obs".to_string(),
            release: None,
            attribute: None,
            update_project_attribute: None,
            target_project: None,
            version: false,
        }
    }

    /// A `BranchArgs` naming a valid Gitea branch: each backend
    /// error test varies one field from it.
    fn gitea_branch_args() -> BranchArgs {
        BranchArgs {
            package: "foo".to_string(),
            backend: "gitea".to_string(),
            release: Some("leap-16.0".to_string()),
            attribute: None,
            update_project_attribute: None,
            target_project: None,
            version: false,
        }
    }

    #[test]
    fn branch_backend_builds_both_arms() {
        assert!(matches!(
            branch_backend(&obs_branch_args()).unwrap(),
            BranchBackend::Obs
        ));
        match branch_backend(&gitea_branch_args()).unwrap() {
            BranchBackend::Gitea { release } => assert_eq!(release, "leap-16.0"),
            BranchBackend::Obs => panic!("wrong backend"),
        }
    }

    #[test]
    fn branch_backend_refuses_the_other_arms_flags() {
        // A Gitea flag on an OBS branch, and OBS flags on a Gitea
        // branch: refused as UnsupportedFlagForBackend, naming the
        // flag.
        let mut args = obs_branch_args();
        args.release = Some("leap-16.0".to_string());
        let err = branch_backend(&args).expect_err("a Gitea flag on an OBS branch must fail");
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(err.to_string().contains("--release"));
        let mut args = gitea_branch_args();
        args.attribute = Some("OBS:Maintained".to_string());
        let err = branch_backend(&args).expect_err("an OBS flag on a Gitea branch must fail");
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(err.to_string().contains("--attribute"));
        let mut args = gitea_branch_args();
        args.update_project_attribute = Some("OBS:UpdateProject".to_string());
        let err = branch_backend(&args).expect_err("an OBS flag on a Gitea branch must fail");
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(err.to_string().contains("--update-project-attribute"));
        let mut args = gitea_branch_args();
        args.version = true;
        let err = branch_backend(&args).expect_err("an OBS flag on a Gitea branch must fail");
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(err.to_string().contains("--version"));
    }

    #[test]
    fn branch_backend_requires_the_gitea_release_and_names_an_unknown_backend() {
        let mut args = gitea_branch_args();
        args.release = None;
        let err = branch_backend(&args).expect_err("a missing --release must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("--release"));
        let mut args = obs_branch_args();
        args.backend = "bogus".to_string();
        let err = branch_backend(&args).expect_err("an unknown --backend must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("unknown maintenance backend"));
        assert!(err.to_string().contains("bogus"));
    }

    #[test]
    fn gitea_branch_result_text_renders_every_field() {
        let result = GiteaMaintenanceBranchResult {
            owner: "fbui".to_string(),
            repo: "foo".to_string(),
            branch: "slfo-1.2".to_string(),
            head: "e490820bfabf010f5f267335067a52757aca72af2f62b02e38dad0d43a50f7aa".to_string(),
            scmsync: "https://src.opensuse.org/fbui/foo#slfo-1.2".to_string(),
            target_project: "home:scarabeus_iv:branches:OBS_Maintained:foo".to_string(),
            target_package: "foo".to_string(),
        };
        let text = render_gitea_branch_result_text("foo", &result);
        assert_eq!(
            text,
            "package: foo\ndry_run: false\nfork: fbui/foo#slfo-1.2\nscmsync: https://src.opensuse.org/fbui/foo#slfo-1.2\ntarget_project: home:scarabeus_iv:branches:OBS_Maintained:foo\ntarget_package: foo"
        );
        let payload = gitea_branch_result_json("foo", &result);
        assert_eq!(payload["backend"], "gitea");
        assert_eq!(
            payload["head"],
            "e490820bfabf010f5f267335067a52757aca72af2f62b02e38dad0d43a50f7aa"
        );
        // Agreement: every identifying field in the JSON appears in
        // the text — except the head SHA, which is JSON-only: the
        // text names the fork, the payload pins the commit.
        for key in [
            "owner",
            "repo",
            "branch",
            "scmsync",
            "target_project",
            "target_package",
        ] {
            let field = payload[key].as_str().unwrap();
            assert!(text.contains(field), "{field} missing from text");
        }
    }

    #[test]
    fn submit_parses_backend_and_arm_flags() {
        match maintenance_command(&[
            "geectl",
            "maintenance",
            "submit",
            "--backend",
            "obs",
            "--source-project",
            "home:alice:branches:OBS_Maintained:foo",
            "--source-package",
            "foo",
            "--target-project",
            "openSUSE:Maintenance",
            "--description",
            "Maintenance incident for foo",
        ]) {
            MaintenanceCommand::Submit(args) => {
                assert_eq!(args.backend, "obs");
                assert_eq!(
                    args.source_project.as_deref(),
                    Some("home:alice:branches:OBS_Maintained:foo")
                );
                assert_eq!(args.source_package, vec!["foo".to_string()]);
                assert_eq!(args.target_project.as_deref(), Some("openSUSE:Maintenance"));
                assert_eq!(
                    args.description.as_deref(),
                    Some("Maintenance incident for foo")
                );
            }
            MaintenanceCommand::MaintainedInstances(_) => panic!("wrong subcommand"),
            MaintenanceCommand::MaintenanceBranch(_) => panic!("wrong subcommand"),
        }
        match maintenance_command(&[
            "geectl",
            "maintenance",
            "submit",
            "--backend",
            "gitea",
            "--repo",
            "pool/foo",
            "--head",
            "leap-16.0-update",
            "--base",
            "leap-16.0",
            "--title",
            "Update foo",
        ]) {
            MaintenanceCommand::Submit(args) => {
                assert_eq!(args.backend, "gitea");
                assert_eq!(args.repo.as_deref(), Some("pool/foo"));
                assert_eq!(args.head.as_deref(), Some("leap-16.0-update"));
                assert_eq!(args.base.as_deref(), Some("leap-16.0"));
                assert_eq!(args.title.as_deref(), Some("Update foo"));
            }
            MaintenanceCommand::MaintainedInstances(_) => panic!("wrong subcommand"),
            MaintenanceCommand::MaintenanceBranch(_) => panic!("wrong subcommand"),
        }
    }

    /// A `SubmitArgs` naming a valid OBS filing: each error test
    /// varies one field from it.
    fn obs_submit_args() -> SubmitArgs {
        SubmitArgs {
            backend: "obs".to_string(),
            source_project: Some("home:alice:branches:OBS_Maintained:foo".to_string()),
            source_package: vec!["foo".to_string()],
            target_project: Some("openSUSE:Maintenance".to_string()),
            release_project: None,
            description: Some("Maintenance incident for foo".to_string()),
            with_cleanup: false,
            repo: None,
            head: None,
            base: None,
            title: None,
            body: None,
            draft: false,
        }
    }

    /// A `SubmitArgs` naming a valid Gitea filing: each error test
    /// varies one field from it.
    fn gitea_submit_args() -> SubmitArgs {
        SubmitArgs {
            backend: "gitea".to_string(),
            source_project: None,
            source_package: vec![],
            target_project: None,
            release_project: None,
            description: None,
            with_cleanup: false,
            repo: Some("pool/foo".to_string()),
            head: Some("leap-16.0-update".to_string()),
            base: Some("leap-16.0".to_string()),
            title: Some("Update foo".to_string()),
            body: None,
            draft: false,
        }
    }

    #[test]
    fn submit_target_refuses_a_malformed_gitea_head() {
        // A qualified maintenance head reports the shape, like the
        // pull-request submit path — a bare head stays legal.
        let mut args = gitea_submit_args();
        args.head = Some("pool:leap-16.0:extra".to_string());
        let err = submit_target(&args).expect_err("a malformed --head must report the shape");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("expected owner:branch"));
    }

    #[test]
    fn submit_target_builds_both_arms() {
        match submit_target(&obs_submit_args()) {
            Ok(MaintenanceTarget::Obs(payload)) => {
                assert_eq!(
                    payload.source_project(),
                    "home:alice:branches:OBS_Maintained:foo"
                );
                assert_eq!(payload.source_packages().len(), 1);
                assert_eq!(payload.source_packages()[0], "foo");
                assert_eq!(payload.target_project(), "openSUSE:Maintenance");
            }
            Ok(_) => panic!("wrong target"),
            Err(err) => panic!("valid OBS args must build: {err}"),
        }
        match submit_target(&gitea_submit_args()) {
            Ok(MaintenanceTarget::Gitea {
                owner,
                repo,
                options,
            }) => {
                assert_eq!(owner, "pool");
                assert_eq!(repo, "foo");
                assert_eq!(options.head, "leap-16.0-update");
                assert_eq!(options.base, "leap-16.0");
                assert_eq!(options.title, "Update foo");
            }
            Ok(_) => panic!("wrong target"),
            Err(err) => panic!("valid Gitea args must build: {err}"),
        }
    }

    #[test]
    fn submit_target_refuses_the_other_arms_flags() {
        // A Gitea flag on an OBS filing, and an OBS flag on a
        // Gitea filing: refused as UnsupportedFlagForBackend,
        // naming the flag. The bool flags are the subtle case: a
        // set bool is a set flag too.
        let mut args = obs_submit_args();
        args.repo = Some("pool/foo".to_string());
        let err = submit_target(&args).expect_err("a Gitea flag on an OBS filing must fail");
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(err.to_string().contains("--repo"));
        let mut args = obs_submit_args();
        args.draft = true;
        let err = submit_target(&args).expect_err("a Gitea flag on an OBS filing must fail");
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(err.to_string().contains("--draft"));
        let mut args = gitea_submit_args();
        args.source_project = Some("home:alice:branches:OBS_Maintained:foo".to_string());
        let err = submit_target(&args).expect_err("an OBS flag on a Gitea filing must fail");
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(err.to_string().contains("--source-project"));
        let mut args = gitea_submit_args();
        args.with_cleanup = true;
        let err = submit_target(&args).expect_err("an OBS flag on a Gitea filing must fail");
        assert_eq!(err.kind(), ErrorKind::UnsupportedFlagForBackend);
        assert!(err.to_string().contains("--with-cleanup"));
    }

    #[test]
    fn submit_target_requires_each_arms_flags() {
        // Each arm's required flag, missing in turn: InvalidInput
        // naming the flag.
        let mut args = obs_submit_args();
        args.source_project = None;
        let err = submit_target(&args).expect_err("a missing --source-project must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("--source-project"));
        let mut args = obs_submit_args();
        args.source_package = vec![];
        let err = submit_target(&args).expect_err("a missing --source-package must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("--source-package"));
        let mut args = obs_submit_args();
        args.target_project = None;
        let err = submit_target(&args).expect_err("a missing --target-project must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("--target-project"));
        let mut args = obs_submit_args();
        args.description = None;
        let err = submit_target(&args).expect_err("a missing --description must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("--description"));
        let mut args = gitea_submit_args();
        args.repo = None;
        let err = submit_target(&args).expect_err("a missing --repo must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("--repo"));
        let mut args = gitea_submit_args();
        args.head = None;
        let err = submit_target(&args).expect_err("a missing --head must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("--head"));
        let mut args = gitea_submit_args();
        args.base = None;
        let err = submit_target(&args).expect_err("a missing --base must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("--base"));
        let mut args = gitea_submit_args();
        args.title = None;
        let err = submit_target(&args).expect_err("a missing --title must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("--title"));
    }

    #[test]
    fn submit_target_rejects_an_unknown_backend() {
        let mut args = obs_submit_args();
        args.backend = "bogus".to_string();
        let err = submit_target(&args).expect_err("an unknown --backend must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("unknown pull-request backend"));
    }

    #[test]
    fn submit_payload_carries_freshness_and_plan() {
        // The payload shape mirrors the pull-request group's:
        // freshness is present (null here — neither arm sets it)
        // and the plan appears in dry-run only.
        let submitted = Submitted {
            reference: PullRequestRef::Obs(1402881),
            superseded: vec![PullRequestRef::Obs(1402880)],
            provenance: None,
            freshness: None,
        };
        let live = submit_payload(&Some(submitted), &dry_run_for(true, &Debug::disabled()))
            .expect("a filed payload must render");
        assert_eq!(live["freshness"], Value::Null);
        assert!(live.get("plan").is_none());
        let dry = submit_payload(&None, &dry_run_for(false, &Debug::disabled()))
            .expect("a dry-run payload must render");
        assert_eq!(dry["reference"], Value::Null);
        assert_eq!(dry["freshness"], Value::Null);
        assert_eq!(dry["plan"], Value::Array(vec![]));
    }

    #[test]
    fn dry_run_mode_follows_live() {
        match maintenance_command(&[
            "geectl",
            "maintenance",
            "maintenance-branch",
            "--package",
            "foo",
        ]) {
            MaintenanceCommand::MaintenanceBranch(args) => {
                assert_eq!(args.package, "foo");
            }
            MaintenanceCommand::MaintainedInstances(_) => panic!("wrong subcommand"),
            MaintenanceCommand::Submit(_) => panic!("wrong subcommand"),
        }
        assert!(dry_run_for(false, &Debug::disabled()).enabled());
        assert!(!dry_run_for(true, &Debug::disabled()).enabled());
    }

    #[test]
    fn global_live_flag_parses_before_and_after_the_subcommand() {
        let cli = parse(&[
            "geectl",
            "--live",
            "maintenance",
            "maintenance-branch",
            "--package",
            "foo",
        ]);
        assert!(cli.live);
        let cli = parse(&[
            "geectl",
            "maintenance",
            "maintenance-branch",
            "--package",
            "foo",
            "--live",
        ]);
        assert!(cli.live);
        let cli = parse(&[
            "geectl",
            "maintenance",
            "maintenance-branch",
            "--package",
            "foo",
        ]);
        assert!(!cli.live);
    }

    #[test]
    fn parse_rejects_the_old_positional_form_and_a_missing_package() {
        // The pre-rewrite positional form is gone: the package must
        // be named with --package.
        assert!(
            TestCli::try_parse_from(["geectl", "maintenance", "maintenance-branch", "foo"])
                .is_err()
        );
        assert!(
            TestCli::try_parse_from(["geectl", "maintenance", "maintained-instances", "foo"])
                .is_err()
        );
        assert!(TestCli::try_parse_from(["geectl", "maintenance", "maintenance-branch"]).is_err());
        assert!(
            TestCli::try_parse_from(["geectl", "maintenance", "maintained-instances"]).is_err()
        );
    }

    #[test]
    fn branch_options_rejects_invalid_attribute_and_target() {
        assert!(branch_options(Some("bogus"), None, None).is_err());
        assert!(branch_options(None, Some("bogus"), None).is_err());
        assert!(branch_options(None, None, Some("foo/bar")).is_err());
        assert!(branch_options(None, None, None).is_ok());
    }

    #[test]
    fn instance_json_renders_missing_devel_as_null() {
        let value = instance_json(&fixture_instances()[1]);
        assert_eq!(value["source_project"], "openSUSE:Leap:15.5:Update");
        assert_eq!(value["devel_project"], Value::Null);
        assert_eq!(value["devel_package"], Value::Null);
        assert_eq!(value["target_package"], "foo.openSUSE_Leap_15.5_Update");
    }

    #[test]
    fn instances_text_is_a_table_with_every_identifying_field() {
        let instances = fixture_instances();
        let payload: Vec<Value> = instances.iter().map(instance_json).collect();
        let text = render_instances_text("foo", &instances);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4, "text:\n{text}");
        assert_eq!(lines[0], "package: foo");
        assert_eq!(
            lines[1].split_whitespace().collect::<Vec<_>>(),
            [
                "SOURCE_PROJECT",
                "SOURCE_PACKAGE",
                "DEVEL_PROJECT",
                "DEVEL_PACKAGE",
                "TARGET_PROJECT",
                "TARGET_PACKAGE"
            ]
        );
        assert!(lines[2].contains("openSUSE:Leap:15.6:Update"));
        assert!(lines[2].contains("devel:languages:python"));
        assert!(lines[3].contains("openSUSE:Leap:15.5:Update"));
        assert!(lines[3].contains(" - "), "text:\n{text}");
        assert!(
            !lines.iter().any(|line| line.ends_with(' ')),
            "no trailing spaces:\n{text}"
        );
        // Agreement: every identifying field in the JSON appears in
        // the text.
        for value in &payload {
            for key in [
                "source_project",
                "source_package",
                "target_project",
                "target_package",
            ] {
                let field = value[key].as_str().unwrap();
                assert!(text.contains(field), "{field} missing from text");
            }
            if let Some(devel) = value["devel_project"].as_str() {
                assert!(text.contains(devel), "{devel} missing from text");
            }
        }
    }

    #[test]
    fn instances_text_empty_is_explicit() {
        assert_eq!(
            render_instances_text("foo", &[]),
            "no maintained instances for foo"
        );
    }

    #[test]
    fn branch_result_text_renders_present_fields_only() {
        let full = MaintenanceBranchResult {
            target_project: "home:alice:branches:OBS_Maintained:foo".to_string(),
            target_package: Some("foo".to_string()),
            source_project: Some("openSUSE:Leap:15.6:Update".to_string()),
            source_package: Some("foo".to_string()),
        };
        let text = render_branch_result_text("foo", &full);
        assert_eq!(
            text,
            "package: foo\ndry_run: false\ntarget_project: home:alice:branches:OBS_Maintained:foo\ntarget_package: foo\nsource_project: openSUSE:Leap:15.6:Update\nsource_package: foo"
        );
        let payload = branch_result_json("foo", &full);
        for key in [
            "package",
            "target_project",
            "target_package",
            "source_project",
            "source_package",
        ] {
            let field = payload[key].as_str().unwrap();
            assert!(text.contains(field), "{field} missing from text");
        }
        assert!(text.contains("dry_run: false"), "dry_run missing from text");
        let partial = MaintenanceBranchResult {
            target_project: "home:alice:branches:OBS_Maintained:foo".to_string(),
            target_package: None,
            source_project: None,
            source_package: None,
        };
        assert_eq!(
            render_branch_result_text("foo", &partial),
            "package: foo\ndry_run: false\ntarget_project: home:alice:branches:OBS_Maintained:foo"
        );
        assert_eq!(
            branch_result_json("foo", &partial)["target_package"],
            Value::Null
        );
    }

    #[test]
    fn dry_run_plan_renders_verbatim() {
        let dry_run = DryRun::default();
        assert!(!dry_run.allow("branch maintained package foo"));
        let plan = dry_run.plan();
        assert_eq!(
            plan,
            vec!["[dry-run] would: branch maintained package foo".to_string()]
        );
        assert_eq!(
            plan.join("\n"),
            "[dry-run] would: branch maintained package foo"
        );
    }

    #[test]
    fn dry_run_text_opens_with_the_coordinate_header() {
        let text = render_dry_run_text(
            "foo",
            &["[dry-run] would: branch maintained package foo".to_string()],
        );
        assert_eq!(
            text,
            "package: foo\ndry_run: true\n[dry-run] would: branch maintained package foo"
        );
    }
}
