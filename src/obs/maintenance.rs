use super::common::map_maintenance_permission_denied;
use super::find_element_tag;
use super::parse_status_ok;
use super::tag_attr;
use super::DevelGuardBypass;
use super::DryRun;
use super::MaintainedInstance;
use super::MaintenanceBranchOptions;
use super::MaintenanceBranchResult;
use super::ObsClient;
use super::FACTORY_PROJECT;
use crate::auth::snapshot_env;
use crate::error::ErrorKind;
use crate::error::GeectlError;
use crate::obs_name::{is_maintained_product, is_plausible_devel_target, valid_obs_name};
use crate::url::build_url;

/// Refuse a write into a maintained product: the target project
/// is a released product (`*:Update`) or a maintenance project
/// (`openSUSE:Maintenance`, or an incident project
/// `openSUSE:Maintenance:<id>`). A write that succeeded would land
/// in a released product, or bypass the maintenance incident
/// process. The route is `maintenance maintenance-branch` plus a
/// maintenance incident request, never a direct write. `operation`
/// names the refused leaf (`commit`, `upload-file`, `copy-package`,
/// `branch-package`, `maintenance-branch`, `branch create`,
/// `detach-branch`).
pub(crate) fn refuse_maintained_product_target(
    project: &str,
    operation: &str,
) -> Result<(), GeectlError> {
    if is_maintained_product(project) {
        // A maintenance-project write would bypass the incident process;
        // an `:Update` write would land in a released product.
        let reason =
            if project == "openSUSE:Maintenance" || project.starts_with("openSUSE:Maintenance:") {
                "the write would bypass the maintenance incident process"
            } else {
                "the write would land in a released product"
            };
        return Err(GeectlError::new(
            ErrorKind::MaintainedProductWrite,
            format!("refusing to {operation} into maintained product {project}: {reason}"),
        ));
    }
    Ok(())
}

/// The opt-in variable for the devel-project write guard:
/// `GEECTL_GUARD_DEVEL_WRITES=1` in the real process
/// environment, else the loaded `.env` file: the real
/// environment wins over the same key in the file, like
/// `GEECTL_DEBUG`. Only the literal value `1` opts in, like
/// `GEECTL_DEBUG` and `GEECTL_DOTENV`.
///
/// The guard covers direct package writes into the package's
/// own devel project: `commit`, `upload-file`, `copy-package`
/// (including the cross-instance copy and `detach-branch`),
/// `delete-file`, `set-package-meta`,
/// `update-package-meta-from-spec`, and `undelete-package`.
/// Project-scoped writes carry no package to resolve a devel
/// mapping from, so `set-project-meta` and `undelete-project`
/// are not covered. `delete-package` and `delete-link` are
/// likewise not covered.
pub(crate) const DEVEL_WRITE_GUARD_VAR: &str = "GEECTL_GUARD_DEVEL_WRITES";

/// Whether the value of the opt-in variable opts into the
/// devel-project write guard. Pure, for tests: the
/// real-environment read is in [`devel_write_guard_enabled`].
fn devel_write_guard_enabled_from(value: Option<&str>) -> bool {
    value == Some("1")
}

/// Whether the devel-project write guard is opted in, resolved
/// from the real process environment first, else the loaded
/// `.env` file ([`snapshot_env`]): a user opting in via `.env`
/// gets the guard, and a real-environment value wins over the
/// file. A set variable that is not valid UTF-8, or a malformed
/// `.env` file, is an error, never a silent opt-out.
pub(crate) fn devel_write_guard_enabled() -> Result<bool, GeectlError> {
    let snapshot = snapshot_env(&[DEVEL_WRITE_GUARD_VAR])?;
    Ok(devel_write_guard_enabled_from(
        snapshot.get(DEVEL_WRITE_GUARD_VAR).map(String::as_str),
    ))
}

/// Refuse a write into a devel project while the opt-in guard is
/// on: the target project is the devel project of the package
/// being written (`devel_project` in Factory names it), and the
/// target is a plausible devel target — the rule is to branch the
/// package into the home project first and iterate there. A
/// package with no devel mapping in Factory has nothing to
/// protect, so it is allowed; a failed lookup is an error, never
/// a silent allow. `bypass` is the `--force` bypass
/// ([`DevelGuardBypass::Bypass`]). The refusal runs before the
/// dry-run plan, like the maintained-product refusal, so the plan
/// refuses a write the live path would refuse. `operation` names
/// the refused leaf (`commit`, `upload-file`, `copy-package`,
/// `delete-file`, `set-package-meta`,
/// `update-package-meta-from-spec`, `undelete-package`,
/// `detach-branch`).
///
/// The cheap checks run first: a bypassed write, and a target
/// that cannot be a devel project, never read the environment
/// ([`snapshot_env`]) or the Factory record — the per-call
/// environment snapshot and the devel lookup run only where the
/// target can be a devel project.
pub(crate) fn refuse_devel_project_target(
    client: &ObsClient,
    project: &str,
    package: &str,
    operation: &str,
    bypass: DevelGuardBypass,
) -> Result<(), GeectlError> {
    // A bypassed write, and a target that cannot be a devel
    // project, never reach the environment or the network: the
    // guard opt-in is resolved only for a plausible devel target.
    if bypass.bypasses() || !is_plausible_devel_target(project) {
        return Ok(());
    }
    if !devel_write_guard_enabled()? {
        return Ok(());
    }
    match client.devel_project(FACTORY_PROJECT, package)? {
        Some((devel_project, _)) if devel_project.as_str() == project => {
            Err(GeectlError::new(
                ErrorKind::DevelProjectWrite,
                format!(
                    "refusing to {operation} into devel project {project} for package {package}: branch the package into your home project first, or pass --force"
                ),
            ))
        }
        _ => Ok(()),
    }
}

/// Refuse deleting a package that is the devel package of another
/// package: the devel link lives on the dependent package's meta
/// (`devel project package` in the dependent), so the guard searches
/// for packages naming `project`/`package` as their devel package
/// and refuses while any exist, naming them sorted. Deleting the
/// devel package breaks the dependent's link to it, and the way
/// out is to move the devel link first with change_devel (source =
/// the new devel project, target = the package). `force` does not
/// bypass it: the server's weak-dependency guard is bypassed by
/// `force=1`, so this guard is what stands between a forced delete
/// and a broken dependent leaf. A failed search is an error, never
/// a silent allow.
pub(crate) fn refuse_delete_of_devel_package(
    client: &ObsClient,
    project: &str,
    package: &str,
) -> Result<(), GeectlError> {
    let mut dependents: Vec<String> = client
        .search_packages_by_devel_package(project, package)?
        .into_iter()
        .map(|match_| format!("{}/{}", match_.project, match_.name))
        .collect();
    dependents.sort();
    dependents.dedup();
    if dependents.is_empty() {
        return Ok(());
    }
    Err(GeectlError::new(
        ErrorKind::InvalidInput,
        format!(
            "refusing to delete {project}/{package}: it is the devel package of {}; move the devel link first with change_devel (source = the new devel project, target = the package)",
            dependents.join(", ")
        ),
    ))
}

/// The maintained instances in a dry-run branch report:
/// `<collection><package project package><devel project package/>?
/// <target project package/></package>...</collection>`. None when
/// the body is not a collection at all, or when a package element is
/// malformed (missing source names, or no target). An empty
/// collection reads as an empty list, not None. The report's target
/// package carries the source project appended, colons intact; the
/// parser translates `:` to `_`, matching the live branch name. A
/// network name that is not a valid OBS name is malformed, never
/// stored: an invalid target would only fail later, when reused.
pub(crate) fn parse_maintained_instances(body: &str) -> Option<Vec<MaintainedInstance>> {
    if !body.contains("<collection") {
        return None;
    }
    let mut instances = Vec::new();
    let mut rest = body;
    while let Some(pos) = rest.find("<package") {
        let after_tag = &rest[pos + "<package".len()..];
        let first = after_tag.chars().next()?;
        if !(first.is_whitespace() || first == '/' || first == '>') {
            rest = after_tag;
            continue;
        }
        let end = after_tag.find('>')?;
        let tag = &after_tag[..end];
        let source_project = tag_attr(tag, "project")?;
        let source_package = tag_attr(tag, "package")?;
        if tag.trim_end().ends_with('/') {
            // Self-closing: no children, so no target — malformed.
            return None;
        }
        let after_open = &after_tag[end + 1..];
        let close = after_open.find("</package>")?;
        let inner = &after_open[..close];
        // Optional <devel project package/>: only when the package
        // has a devel package to copy newer sources from.
        let (devel_project, devel_package) = match find_element_tag(inner, "devel") {
            Some(devel_tag) => (
                Some(tag_attr(devel_tag, "project")?),
                Some(tag_attr(devel_tag, "package")?),
            ),
            None => (None, None),
        };
        let target_tag = find_element_tag(inner, "target")?;
        let target_project = tag_attr(target_tag, "project")?;
        // The report names the target package with the source project
        // appended, colons intact (`foo.openSUSE:Leap:15.6:Update`);
        // the live branch translates `:` to `_`, so the listing does
        // the same — otherwise it would report a package name that
        // never lands.
        let target_package = tag_attr(target_tag, "package")?.replace(':', "_");
        // Every network name is validated before it is stored: an
        // invalid name from the server is a malformed report, not a
        // listing to hand back.
        if !valid_obs_name(&source_project)
            || !valid_obs_name(&source_package)
            || !valid_obs_name(&target_project)
            || !valid_obs_name(&target_package)
            || !devel_project.as_deref().is_none_or(valid_obs_name)
            || !devel_package.as_deref().is_none_or(valid_obs_name)
        {
            return None;
        }
        instances.push(MaintainedInstance {
            source_project,
            source_package,
            devel_project,
            devel_package,
            target_project,
            target_package,
        });
        rest = &after_open[close + "</package>".len()..];
    }
    Some(instances)
}

/// The branch result in a `render_ok` branch response:
/// `<status code="ok"><data name="target_project">...</data>...`.
/// `target_project` is required; the rest is present only for a
/// single-package branch. None when the status is not ok or the
/// target project is missing. A nameless or self-closing `<data>`
/// element is skipped — the parser anticipates extensions, so an
/// element it cannot read must not abort the whole parse — and a
/// network name that is not a valid OBS name is malformed, never
/// stored.
pub(crate) fn parse_maintenance_branch_result(body: &str) -> Option<MaintenanceBranchResult> {
    if !parse_status_ok(body) {
        return None;
    }
    let mut target_project = None;
    let mut target_package = None;
    let mut source_project = None;
    let mut source_package = None;
    let mut rest = body;
    while let Some(pos) = rest.find("<data") {
        let after_tag = &rest[pos + "<data".len()..];
        let first = after_tag.chars().next()?;
        if !(first.is_whitespace() || first == '>') {
            rest = after_tag;
            continue;
        }
        let end = after_tag.find('>')?;
        let tag = &after_tag[..end];
        if tag.trim_end().ends_with('/') {
            // Self-closing: no value to read; skip the element.
            rest = &after_tag[end + 1..];
            continue;
        }
        let inner = &after_tag[end + 1..];
        let close = inner.find("</data>")?;
        let value = &inner[..close];
        // Nameless: skip the element instead of aborting the parse.
        let Some(name) = tag_attr(tag, "name") else {
            rest = &inner[close + "</data>".len()..];
            continue;
        };
        if !value.is_empty() {
            match name.as_str() {
                "target_project" => target_project = Some(value.to_string()),
                "target_package" => target_package = Some(value.to_string()),
                "project" => source_project = Some(value.to_string()),
                "package" => source_package = Some(value.to_string()),
                _ => {}
            }
        }
        rest = &inner[close + "</data>".len()..];
    }
    // Every network name is validated before it is stored: an invalid
    // name from the server is a malformed response, not a result to
    // hand back.
    let target_project = target_project?;
    if !valid_obs_name(&target_project)
        || !target_package.as_deref().is_none_or(valid_obs_name)
        || !source_project.as_deref().is_none_or(valid_obs_name)
        || !source_package.as_deref().is_none_or(valid_obs_name)
    {
        return None;
    }
    Some(MaintenanceBranchResult {
        target_project,
        target_package,
        source_project,
        source_package,
    })
}

/// The server's diagnosis for the one 404 the branch dry-run
/// answers with no maintained instances: `BranchPackage` raises
/// `NotFoundError` with exactly this message when the attribute
/// search finds nothing (`find_packages_to_branch`, OBS
/// `branch_package.rb`). The transport carries the server's
/// `<summary>` in the 404 error's context, so the match reads
/// that diagnosis. Any other 404 carries a different diagnosis —
/// `Package not found: ...` for a link target deleted after
/// instances were found, `Attribute Type NOPE:X does not exist`
/// for a nonexistent `--attribute` — and must fail closed, never
/// read as "no maintained instances".
pub(crate) const NO_MAINTAINED_INSTANCES_DIAGNOSIS: &str = "no packages found by search criteria";

/// True when `err` is the branch dry-run's no-match 404: the
/// server found no maintained instance. Any other error — a
/// differently-worded 404, a bare 404 with no diagnosis, a 410 —
/// is a failed lookup, never an empty list.
fn is_no_maintained_instances(err: &GeectlError) -> bool {
    // The transport maps both 404 and 410 to NotFound, so the
    // kind alone cannot tell them apart: only a 404 carrying the
    // no-match diagnosis is the empty answer. A 410 (gone for
    // good) carrying the same words is a failed lookup.
    err.kind() == ErrorKind::NotFound
        && err.context.contains("returned 404")
        && err.context.contains(NO_MAINTAINED_INSTANCES_DIAGNOSIS)
}

impl<'a> ObsClient<'a> {
    /// List the maintained instances of `package`: the projects
    /// carrying `options`' attribute that the package exists in,
    /// with where a branch would land. This is the dry-run branch
    /// call (`POST /source?cmd=branch&dryrun=1`) — it reports, it
    /// does not branch. The update project attribute in `options`
    /// decides which update project the report branches from.
    /// Requires credentials; a 404 carrying the server's no-match
    /// diagnosis is the empty answer (no maintained instances),
    /// never an error; any other 404 — a link target deleted after
    /// instances were found, an unknown attribute — is an error,
    /// never an empty list; any other unexpected response is an
    /// error too.
    pub fn maintained_instances(
        &self,
        package: &str,
        options: &MaintenanceBranchOptions,
    ) -> Result<Vec<MaintainedInstance>, GeectlError> {
        if !valid_obs_name(package) {
            return Err(GeectlError::new(
                ErrorKind::InvalidInput,
                format!("invalid OBS package name: {package:?}"),
            ));
        }
        let url = build_url(
            &self.base,
            &["source"],
            &self.branch_query(package, options, true),
        );
        if !self.has_auth() {
            return Err(GeectlError::new(
                ErrorKind::ConfigError,
                "listing maintained instances requires OBS credentials (GEECTL_OBS_APIKEY[_FILE] or GEECTL_OBS_USERNAME + GEECTL_OBS_PASSWORD[_FILE])",
            ));
        }
        // Only the no-match 404 is the empty answer: the branch
        // command raises NotFoundError ("no packages found by
        // search criteria") when no maintained instance matches,
        // so an empty collection never comes back. A 404 raised
        // after instances were found — a deleted link target, an
        // unreadable one — or for an unknown attribute carries a
        // different diagnosis, and reading it as empty would let
        // the delete guards pass a package that is still shipped.
        // Any other failure still fails closed.
        let body = match self.http.post(&url, "", &self.credentials) {
            Ok(body) => body,
            Err(err) if is_no_maintained_instances(&err) => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        parse_maintained_instances(&body).ok_or_else(|| {
            GeectlError::new(
                ErrorKind::ServerError,
                "unexpected OBS branch dry-run response",
            )
        })
    }

    /// The Version of `package` in `project`, from the source
    /// revision (`GET /source/<project>/<package>?view=info`):
    /// the `version` attribute of the `<sourceinfo>` element —
    /// the same read `osc mbranch --version` makes per maintained
    /// instance. None when the server reports no version (the
    /// attribute absent, empty, or `unknown`): a package with no
    /// spec carries no version. A missing `<sourceinfo>` element
    /// is a server error, never a silent None; a 404 propagates —
    /// the caller listed the instance, so a vanished source is
    /// inconsistent state, not an absent version.
    pub fn source_version(
        &self,
        project: &str,
        package: &str,
    ) -> Result<Option<String>, GeectlError> {
        for (label, value) in [("project", project), ("package", package)] {
            if !valid_obs_name(value) {
                return Err(GeectlError::new(
                    ErrorKind::InvalidInput,
                    format!("invalid OBS {label} name: {value:?}"),
                ));
            }
        }
        let url = build_url(
            &self.base,
            &["source", project, package],
            &[("view", "info")],
        );
        let body = self.http.get_with(&url, &self.credentials)?;
        let element = find_element_tag(&body, "sourceinfo").ok_or_else(|| {
            GeectlError::new(
                ErrorKind::ServerError,
                format!("unexpected OBS sourceinfo response for {project}/{package}"),
            )
        })?;
        Ok(match tag_attr(element, "version") {
            Some(version) if !version.is_empty() && version != "unknown" => Some(version),
            _ => None,
        })
    }

    /// Branch `package` into its maintenance branch project and
    /// return where it landed. A mutation: the package name is
    /// validated first, then the DryRun guard — in dry-run nothing is
    /// branched and None is returned. The branch project defaults to
    /// `home:<user>:branches:OBS_Maintained:<package>` (the attribute,
    /// with `:` → `_`); pass a target project in `options` to override
    /// it; a target naming a maintained product is refused.
    /// Requires credentials; an unexpected response is an error.
    /// The server refuses to branch a package whose sources live in
    /// scmsync ("Fork it instead") — that refusal surfaces as the
    /// server's error.
    pub fn maintenance_branch(
        &self,
        package: &str,
        options: &MaintenanceBranchOptions,
        dry_run: &DryRun,
    ) -> Result<Option<MaintenanceBranchResult>, GeectlError> {
        if !valid_obs_name(package) {
            return Err(GeectlError::new(
                ErrorKind::InvalidInput,
                format!("invalid OBS package name: {package:?}"),
            ));
        }
        // A maintained product is never branched into directly,
        // not even via the target override: the route is the
        // default branch project plus a maintenance incident
        // request.
        if let Some(target) = &options.target_project {
            refuse_maintained_product_target(target, "maintenance-branch")?;
        }
        let what = match &options.target_project {
            Some(target) => format!("branch maintained package {package} to {target}"),
            None => format!("branch maintained package {package}"),
        };
        if !dry_run.allow(&what) {
            return Ok(None);
        }
        let url = build_url(
            &self.base,
            &["source"],
            &self.branch_query(package, options, false),
        );
        if !self.has_auth() {
            return Err(GeectlError::new(
                ErrorKind::ConfigError,
                "branching a maintained package requires OBS credentials (GEECTL_OBS_APIKEY[_FILE] or GEECTL_OBS_USERNAME + GEECTL_OBS_PASSWORD[_FILE])",
            ));
        }
        // A permission denial here names the `:Update` fallback:
        // branch the package from the `:Update` project instead.
        let body = self
            .http
            .post(&url, "", &self.credentials)
            .map_err(|err| map_maintenance_permission_denied(err, &what))?;
        let result = parse_maintenance_branch_result(&body).ok_or_else(|| {
            GeectlError::new(ErrorKind::ServerError, "unexpected OBS branch response")
        })?;
        Ok(Some(result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorKind;
    use crate::obs::test_support::{basic_credentials, run_test_in_subprocess, FakeHttp};

    fn dry_run_report() -> &'static str {
        "<collection><package project=\"openSUSE:Leap:15.6:Update\" package=\"foo\"><devel project=\"devel:languages:python\" package=\"foo\" /><target project=\"home:alice:branches:OBS_Maintained:foo\" package=\"foo.openSUSE:Leap:15.6:Update\" /></package><package project=\"openSUSE:Leap:15.5:Update\" package=\"foo\"><target project=\"home:alice:branches:OBS_Maintained:foo\" package=\"foo.openSUSE:Leap:15.5:Update\" /></package></collection>"
    }

    /// The dry-run branch URL for `foo` with the default
    /// attributes: the key every `foo` dry-run test posts to.
    const DRY_RUN_URL: &str = "https://api.opensuse.org/source?cmd=branch&attribute=OBS%3AMaintained&update_project_attribute=OBS%3AUpdateProject&package=foo&dryrun=1";

    /// The transport-shaped 404 context for the `foo` dry-run:
    /// the URL, the status, and the server's `<summary>`
    /// diagnosis — what the real client carries in the error.
    fn dry_run_not_found(diagnosis: &str) -> String {
        format!("{DRY_RUN_URL} returned 404: {diagnosis}")
    }

    #[test]
    fn maintained_instances_parses_dry_run_report() {
        let http = FakeHttp::new().with_post(
            "https://api.opensuse.org/source?cmd=branch&attribute=OBS%3AMaintained&update_project_attribute=OBS%3AUpdateProject&package=foo&dryrun=1",
            dry_run_report(),
        );
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let instances = client
            .maintained_instances("foo", &MaintenanceBranchOptions::new())
            .unwrap();
        assert_eq!(
            instances,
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
        );
        // The listing is a POST (the branch command), with an empty
        // body, and it carried the credentials.
        let posted = http.post_calls();
        assert_eq!(posted.len(), 1);
        assert_eq!(posted[0].1, "");
        assert!(posted[0].2);
    }

    #[test]
    fn maintained_instances_empty_collection_is_empty() {
        let http = FakeHttp::new().with_post(
            "https://api.opensuse.org/source?cmd=branch&attribute=OBS%3AMaintained&update_project_attribute=OBS%3AUpdateProject&package=foo&dryrun=1",
            "<collection></collection>",
        );
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        assert_eq!(
            client
                .maintained_instances("foo", &MaintenanceBranchOptions::new())
                .unwrap(),
            Vec::<MaintainedInstance>::new()
        );
    }

    #[test]
    fn maintained_instances_not_found_is_empty() {
        // The branch dry-run answers 404 ("no packages found by
        // search criteria") when no maintained instance matches —
        // the server never returns an empty collection — so that
        // 404, and only that 404, is the empty list, not a failed
        // lookup.
        let http = FakeHttp::new().with_post_error_text(
            DRY_RUN_URL,
            ErrorKind::NotFound,
            &dry_run_not_found(NO_MAINTAINED_INSTANCES_DIAGNOSIS),
        );
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        assert_eq!(
            client
                .maintained_instances("foo", &MaintenanceBranchOptions::new())
                .unwrap(),
            Vec::<MaintainedInstance>::new()
        );
    }

    /// The sourceinfo URL for `foo` in the 15.6 update project:
    /// the key every `source_version` test reads.
    const SOURCEINFO_URL: &str =
        "https://api.opensuse.org/source/openSUSE:Leap:15.6:Update/foo?view=info";

    fn sourceinfo_body(version: &str) -> String {
        format!(
            "<sourceinfo project=\"openSUSE:Leap:15.6:Update\" package=\"foo\" srcmd5=\"abc\" verifymd5=\"abc\" rev=\"1\" vrev=\"1\" version=\"{version}\" filename=\"foo.spec\"/>"
        )
    }

    #[test]
    fn source_version_reads_the_version_attribute() {
        let http = FakeHttp::new().with_get(SOURCEINFO_URL, &sourceinfo_body("9.1"));
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        assert_eq!(
            client
                .source_version("openSUSE:Leap:15.6:Update", "foo")
                .unwrap(),
            Some("9.1".to_string())
        );
        // The read is authenticated: the maintained instances it
        // versions may be hidden from the public read.
        let gets = http.get_calls();
        assert_eq!(gets.len(), 1);
        assert_eq!(gets[0].0, SOURCEINFO_URL);
        assert!(gets[0].1);
    }

    #[test]
    fn source_version_unknown_is_none() {
        let http = FakeHttp::new().with_get(SOURCEINFO_URL, &sourceinfo_body("unknown"));
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        assert_eq!(
            client
                .source_version("openSUSE:Leap:15.6:Update", "foo")
                .unwrap(),
            None
        );
    }

    #[test]
    fn source_version_missing_attribute_is_none() {
        let http = FakeHttp::new().with_get(
            SOURCEINFO_URL,
            "<sourceinfo project=\"openSUSE:Leap:15.6:Update\" package=\"foo\" srcmd5=\"abc\" rev=\"1\"/>",
        );
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        assert_eq!(
            client
                .source_version("openSUSE:Leap:15.6:Update", "foo")
                .unwrap(),
            None
        );
    }

    #[test]
    fn source_version_empty_version_is_none() {
        let http = FakeHttp::new().with_get(SOURCEINFO_URL, &sourceinfo_body(""));
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        assert_eq!(
            client
                .source_version("openSUSE:Leap:15.6:Update", "foo")
                .unwrap(),
            None
        );
    }

    #[test]
    fn source_version_not_found_propagates() {
        // A 404 propagates — the caller listed the instance, so a
        // vanished source is inconsistent state, never an absent
        // version.
        let http = FakeHttp::new().with_get_error(SOURCEINFO_URL, ErrorKind::NotFound);
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let err = client
            .source_version("openSUSE:Leap:15.6:Update", "foo")
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }

    #[test]
    fn source_version_missing_sourceinfo_is_a_server_error() {
        let http = FakeHttp::new().with_get(SOURCEINFO_URL, "<collection></collection>");
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let err = client
            .source_version("openSUSE:Leap:15.6:Update", "foo")
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
    }

    #[test]
    fn source_version_rejects_an_invalid_name() {
        let http = FakeHttp::new();
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let err = client
            .source_version("openSUSE:Leap:15.6:Update", "foo bar")
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn maintained_instances_mid_list_not_found_is_error() {
        // A 404 raised after instances were found — a link target
        // deleted mid-list — carries the target's diagnosis, not
        // the no-match one: a failed lookup, never an empty list,
        // so the delete guards fail closed instead of passing a
        // package that is still shipped.
        let http = FakeHttp::new().with_post_error_text(
            DRY_RUN_URL,
            ErrorKind::NotFound,
            &dry_run_not_found("Package not found: openSUSE:Leap:15.6:Update/foo"),
        );
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let err = client
            .maintained_instances("foo", &MaintenanceBranchOptions::new())
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }

    #[test]
    fn maintained_instances_unknown_attribute_not_found_is_error() {
        // A nonexistent --attribute 404s with "Attribute Type
        // NOPE:X does not exist", not the no-match diagnosis: the
        // bogus attribute is an error, never "no maintained
        // instances".
        let url = "https://api.opensuse.org/source?cmd=branch&attribute=NOPE%3AX&update_project_attribute=OBS%3AUpdateProject&package=foo&dryrun=1";
        let http = FakeHttp::new().with_post_error_text(
            url,
            ErrorKind::NotFound,
            &format!("{url} returned 404: Attribute Type NOPE:X does not exist"),
        );
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let options = MaintenanceBranchOptions::new()
            .with_attribute("NOPE:X")
            .unwrap();
        let err = client.maintained_instances("foo", &options).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }

    #[test]
    fn maintained_instances_gone_is_error_not_empty() {
        // A 410 carries the same NotFound kind as a 404, so the
        // diagnosis alone cannot tell them apart: a gone-for-good
        // answer carrying the no-match words is a failed lookup,
        // never "no maintained instances".
        let http = FakeHttp::new().with_post_error_text(
            DRY_RUN_URL,
            ErrorKind::NotFound,
            &format!("{DRY_RUN_URL} returned 410: {NO_MAINTAINED_INSTANCES_DIAGNOSIS}"),
        );
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let err = client
            .maintained_instances("foo", &MaintenanceBranchOptions::new())
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }

    #[test]
    fn maintained_instances_bare_not_found_is_error() {
        // A 404 with no diagnosis at all is a failed lookup too:
        // only the no-match diagnosis reads as empty.
        let http = FakeHttp::new().with_post_error_text(
            DRY_RUN_URL,
            ErrorKind::NotFound,
            &format!("{DRY_RUN_URL} returned 404"),
        );
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let err = client
            .maintained_instances("foo", &MaintenanceBranchOptions::new())
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }

    #[test]
    fn maintained_instances_malformed_is_server_error_not_empty() {
        // Not a collection at all: a failed lookup, never "no
        // maintained instances".
        let http = FakeHttp::new().with_post(
            "https://api.opensuse.org/source?cmd=branch&attribute=OBS%3AMaintained&update_project_attribute=OBS%3AUpdateProject&package=foo&dryrun=1",
            "not xml",
        );
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let err = client
            .maintained_instances("foo", &MaintenanceBranchOptions::new())
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
        // A package element without a target is malformed too.
        let http = FakeHttp::new().with_post(
            "https://api.opensuse.org/source?cmd=branch&attribute=OBS%3AMaintained&update_project_attribute=OBS%3AUpdateProject&package=foo&dryrun=1",
            "<collection><package project=\"openSUSE:Leap:15.6:Update\" package=\"foo\"></package></collection>",
        );
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let err = client
            .maintained_instances("foo", &MaintenanceBranchOptions::new())
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
    }

    #[test]
    fn maintained_instances_without_credentials_fails_closed() {
        let http = FakeHttp::new();
        let client = ObsClient::new(&http);
        let err = client
            .maintained_instances("foo", &MaintenanceBranchOptions::new())
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ConfigError);
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn maintained_instances_rejects_invalid_package_without_http() {
        let http = FakeHttp::new();
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        assert!(client
            .maintained_instances("foo/bar", &MaintenanceBranchOptions::new())
            .is_err());
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn maintenance_branch_live_returns_target() {
        let http = FakeHttp::new().with_post(
            "https://api.opensuse.org/source?cmd=branch&attribute=OBS%3AMaintained&update_project_attribute=OBS%3AUpdateProject&package=foo",
            "<status code=\"ok\"><summary>Ok</summary><data name=\"target_project\">home:alice:branches:OBS_Maintained:foo</data><data name=\"target_package\">foo</data><data name=\"project\">openSUSE:Leap:15.6:Update</data><data name=\"package\">foo</data></status>",
        );
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let dry = DryRun::new(false);
        assert_eq!(
            client
                .maintenance_branch("foo", &MaintenanceBranchOptions::new(), &dry)
                .unwrap(),
            Some(MaintenanceBranchResult {
                target_project: "home:alice:branches:OBS_Maintained:foo".to_string(),
                target_package: Some("foo".to_string()),
                source_project: Some("openSUSE:Leap:15.6:Update".to_string()),
                source_package: Some("foo".to_string()),
            })
        );
        // No dryrun flag on the live call, empty body, credentials sent.
        let posted = http.post_calls();
        assert_eq!(posted.len(), 1);
        assert_eq!(
            posted[0].0,
            "https://api.opensuse.org/source?cmd=branch&attribute=OBS%3AMaintained&update_project_attribute=OBS%3AUpdateProject&package=foo"
        );
        assert_eq!(posted[0].1, "");
        assert!(posted[0].2);
    }

    #[test]
    fn maintenance_branch_multi_package_reports_only_project() {
        // Several packages branched: the server reports only the
        // target project (plus the deprecated targetproject alias,
        // which the parser ignores).
        let http = FakeHttp::new().with_post(
            "https://api.opensuse.org/source?cmd=branch&attribute=OBS%3AMaintained&update_project_attribute=OBS%3AUpdateProject&package=foo",
            "<status code=\"ok\"><summary>Ok</summary><data name=\"target_project\">home:alice:branches:OBS_Maintained:foo</data><data name=\"targetproject\">home:alice:branches:OBS_Maintained:foo</data></status>",
        );
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let dry = DryRun::new(false);
        assert_eq!(
            client
                .maintenance_branch("foo", &MaintenanceBranchOptions::new(), &dry)
                .unwrap(),
            Some(MaintenanceBranchResult {
                target_project: "home:alice:branches:OBS_Maintained:foo".to_string(),
                target_package: None,
                source_project: None,
                source_package: None,
            })
        );
    }

    #[test]
    fn maintenance_branch_dry_run_returns_none_and_posts_nothing() {
        let http = FakeHttp::new();
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let dry = DryRun::default();
        assert_eq!(
            client
                .maintenance_branch("foo", &MaintenanceBranchOptions::new(), &dry)
                .unwrap(),
            None
        );
        assert!(http.post_calls().is_empty());
        assert_eq!(
            dry.plan(),
            vec!["[dry-run] would: branch maintained package foo".to_string()]
        );
    }

    #[test]
    fn maintenance_branch_dry_run_rejects_invalid_package() {
        // Validation runs before the DryRun guard: a dry-run with an
        // invalid package name fails, like the filing methods.
        let http = FakeHttp::new();
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let dry = DryRun::default();
        assert!(client
            .maintenance_branch("foo/bar", &MaintenanceBranchOptions::new(), &dry)
            .is_err());
        assert!(http.post_calls().is_empty());
        assert!(dry.plan().is_empty());
    }

    #[test]
    fn maintenance_branch_with_target_project_override() {
        let options = MaintenanceBranchOptions::new()
            .with_target_project("home:alice:branches:custom")
            .unwrap();
        let http = FakeHttp::new().with_post(
            "https://api.opensuse.org/source?cmd=branch&attribute=OBS%3AMaintained&update_project_attribute=OBS%3AUpdateProject&package=foo&target_project=home%3Aalice%3Abranches%3Acustom",
            "<status code=\"ok\"><summary>Ok</summary><data name=\"target_project\">home:alice:branches:custom</data><data name=\"target_package\">foo</data></status>",
        );
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let dry = DryRun::new(false);
        assert_eq!(
            client
                .maintenance_branch("foo", &options, &dry)
                .unwrap()
                .unwrap()
                .target_project,
            "home:alice:branches:custom".to_string()
        );
    }

    #[test]
    fn maintenance_branch_refuses_a_maintained_product_target_without_http() {
        // The target override is a write like any other: a
        // maintained product is refused live and dry-run alike,
        // before any request.
        let options = MaintenanceBranchOptions::new()
            .with_target_project("openSUSE:Leap:15.6:Update")
            .unwrap();
        let http = FakeHttp::new();
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let err = client
            .maintenance_branch("foo", &options, &DryRun::new(false))
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::MaintainedProductWrite);
        let dry = DryRun::new(true);
        let err = client
            .maintenance_branch("foo", &options, &dry)
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::MaintainedProductWrite);
        assert!(http.post_calls().is_empty());
        assert!(dry.plan().is_empty());
    }

    #[test]
    fn maintenance_branch_without_credentials_fails_closed() {
        let http = FakeHttp::new();
        let client = ObsClient::new(&http);
        let dry = DryRun::new(false);
        let err = client
            .maintenance_branch("foo", &MaintenanceBranchOptions::new(), &dry)
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ConfigError);
        assert!(http.post_calls().is_empty());
    }

    #[test]
    fn maintained_instances_invalid_network_name_is_server_error() {
        // A report naming a project that is not a valid OBS name is
        // malformed, never a listing: the name would only fail later,
        // when reused.
        let http = FakeHttp::new().with_post(
            "https://api.opensuse.org/source?cmd=branch&attribute=OBS%3AMaintained&update_project_attribute=OBS%3AUpdateProject&package=foo&dryrun=1",
            "<collection><package project=\"openSUSE:Leap:15.6:Update!\" package=\"foo\"><target project=\"home:alice:branches:OBS_Maintained:foo\" package=\"foo.openSUSE:Leap:15.6:Update\" /></package></collection>",
        );
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let err = client
            .maintained_instances("foo", &MaintenanceBranchOptions::new())
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
    }

    #[test]
    fn parse_maintenance_branch_result_rejects_non_ok_and_missing_target() {
        assert!(parse_maintenance_branch_result(
            "<status code=\"error\"><summary>nope</summary></status>"
        )
        .is_none());
        assert!(parse_maintenance_branch_result(
            "<status code=\"ok\"><summary>Ok</summary></status>"
        )
        .is_none());
        assert!(parse_maintenance_branch_result("not xml").is_none());
    }

    #[test]
    fn parse_maintenance_branch_result_rejects_an_invalid_network_name() {
        // A target project that is not a valid OBS name is a
        // malformed response, never a result.
        assert!(parse_maintenance_branch_result(
            "<status code=\"ok\"><data name=\"target_project\">home:alice:branches:foo bar</data></status>"
        )
        .is_none());
        assert!(parse_maintenance_branch_result(
            "<status code=\"ok\"><data name=\"target_project\">home:alice:branches:OBS_Maintained:foo</data><data name=\"package\">foo/bar</data></status>"
        )
        .is_none());
    }

    #[test]
    fn parse_maintenance_branch_result_skips_nameless_and_self_closing_data() {
        // A nameless element and a self-closing element are skipped,
        // not fatal: the target project still parses.
        let parsed = parse_maintenance_branch_result(
            "<status code=\"ok\"><data>unlabelled</data><data name=\"target_package\"/><data name=\"target_project\">home:alice:branches:OBS_Maintained:foo</data></status>",
        )
        .unwrap();
        assert_eq!(
            parsed,
            MaintenanceBranchResult {
                target_project: "home:alice:branches:OBS_Maintained:foo".to_string(),
                target_package: None,
                source_project: None,
                source_package: None,
            }
        );
        // A self-closing target project carries no value, so the
        // result is still missing its target.
        assert!(parse_maintenance_branch_result(
            "<status code=\"ok\"><data name=\"target_project\"/></status>"
        )
        .is_none());
    }

    #[test]
    fn maintenance_branch_permission_denied_names_update_fallback() {
        // A permission denial on the maintenance branch names the
        // `:Update` fallback: branch the package from the `:Update`
        // project instead.
        let http = FakeHttp::new().with_post_error(
            "https://api.opensuse.org/source?cmd=branch&attribute=OBS%3AMaintained&update_project_attribute=OBS%3AUpdateProject&package=foo",
            ErrorKind::AuthFailed,
        );
        let client = ObsClient::with_credentials(&http, basic_credentials()).unwrap();
        let err = client
            .maintenance_branch("foo", &MaintenanceBranchOptions::new(), &DryRun::new(false))
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AuthFailed);
        assert!(
            err.to_string()
                .contains("branch the package from the :Update project instead"),
            "error names the :Update fallback: {err}",
        );
    }

    #[test]
    fn maintained_product_target_refusal_names_the_operation() {
        for project in ["openSUSE:Leap:15.6:Update", "openSUSE:Maintenance:1234"] {
            let err = refuse_maintained_product_target(project, "upload-file").unwrap_err();
            assert_eq!(err.kind(), ErrorKind::MaintainedProductWrite);
            assert!(err.to_string().contains(project));
            assert!(err.to_string().contains("upload-file"));
        }
        assert!(refuse_maintained_product_target("home:alice", "commit").is_ok());
        assert!(refuse_maintained_product_target("openSUSE:Factory", "commit").is_ok());
    }

    #[test]
    fn devel_write_guard_opt_in_is_literal_one_only() {
        assert!(devel_write_guard_enabled_from(Some("1")));
        assert!(!devel_write_guard_enabled_from(None));
        assert!(!devel_write_guard_enabled_from(Some("")));
        assert!(!devel_write_guard_enabled_from(Some("true")));
        assert!(!devel_write_guard_enabled_from(Some("0")));
    }

    #[test]
    fn devel_write_guard_opt_in_resolves_real_first_then_dotenv() {
        // The guard reads the merged snapshot (`snapshot_env`):
        // the `.env` value opts in when the real environment
        // leaves the variable unset, and the real value wins
        // when it sets one. The merge itself is `merge_snapshot`,
        // the function `snapshot_env` merges with — the test
        // pins the resolution through it, never the
        // process-global dotenv cache.
        use crate::auth::merge_snapshot;
        use std::collections::HashMap;
        let names = [DEVEL_WRITE_GUARD_VAR];
        let merged = merge_snapshot(
            &names,
            &HashMap::new(),
            &HashMap::from([(DEVEL_WRITE_GUARD_VAR.to_string(), "1".to_string())]),
        );
        assert!(devel_write_guard_enabled_from(
            merged.get(DEVEL_WRITE_GUARD_VAR).map(String::as_str)
        ));
        let merged = merge_snapshot(
            &names,
            &HashMap::from([(DEVEL_WRITE_GUARD_VAR.to_string(), "0".to_string())]),
            &HashMap::from([(DEVEL_WRITE_GUARD_VAR.to_string(), "1".to_string())]),
        );
        assert!(!devel_write_guard_enabled_from(
            merged.get(DEVEL_WRITE_GUARD_VAR).map(String::as_str)
        ));
    }

    #[test]
    fn devel_project_target_refusal_names_each_guarded_operation() {
        run_test_in_subprocess(
            "obs::maintenance::tests::devel_project_target_refusal_names_each_guarded_operation_subprocess_helper",
            &[
                ("GEECTL_GUARD_DEVEL_WRITES", "1"),
                ("GEectl_GUARD_SUBPROCESS", "1"),
            ],
        );
    }

    /// Helper run only as a subprocess by `devel_project_target_refusal_names_each_guarded_operation`: the guard
    /// reads its opt-in from the process environment, which cannot
    /// be set in-process without changing what other tests in the
    /// shared process read. Run directly it does nothing.
    #[test]
    fn devel_project_target_refusal_names_each_guarded_operation_subprocess_helper() {
        if std::env::var("GEectl_GUARD_SUBPROCESS").as_deref() != Ok("1") {
            return;
        }
        // The refusal names the leaf it refused, so the caller
        // knows which operation to retry with `--force`.
        for operation in [
            "commit",
            "upload-file",
            "copy-package",
            "delete-file",
            "set-package-meta",
            "update-package-meta-from-spec",
            "undelete-package",
            "detach-branch",
        ] {
            let http = FakeHttp::new().with_get(
                "https://api.opensuse.org/public/source/openSUSE:Factory/foo/_meta",
                "<package name=\"foo\" project=\"openSUSE:Factory\"><devel project=\"devel:languages:python\" package=\"python-foo\"/></package>",
            );
            let client = ObsClient::new(&http);
            let err = refuse_devel_project_target(
                &client,
                "devel:languages:python",
                "foo",
                operation,
                DevelGuardBypass::Enforce,
            )
            .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::DevelProjectWrite);
            assert!(err.to_string().contains(operation));
        }
    }

    #[test]
    fn devel_project_target_guard_off_by_default() {
        run_test_in_subprocess(
            "obs::maintenance::tests::devel_project_target_guard_off_by_default_subprocess_helper",
            &[
                ("GEECTL_GUARD_DEVEL_WRITES", "0"),
                ("GEectl_GUARD_SUBPROCESS", "1"),
            ],
        );
    }

    /// Helper run only as a subprocess by `devel_project_target_guard_off_by_default`: the guard
    /// reads its opt-in from the process environment, which cannot
    /// be set in-process without changing what other tests in the
    /// shared process read. Run directly it does nothing.
    #[test]
    fn devel_project_target_guard_off_by_default_subprocess_helper() {
        if std::env::var("GEectl_GUARD_SUBPROCESS").as_deref() != Ok("1") {
            return;
        }
        // Guard off: a devel-project target writes, with no HTTP
        // at all — the lookup never runs.
        let http = FakeHttp::new();
        let client = ObsClient::new(&http);
        assert!(refuse_devel_project_target(
            &client,
            "devel:languages:python",
            "foo",
            "commit",
            DevelGuardBypass::Enforce,
        )
        .is_ok());
        assert!(http.get_calls().is_empty());
    }

    #[test]
    fn devel_project_target_refused_when_guard_on() {
        run_test_in_subprocess(
            "obs::maintenance::tests::devel_project_target_refused_when_guard_on_subprocess_helper",
            &[
                ("GEECTL_GUARD_DEVEL_WRITES", "1"),
                ("GEectl_GUARD_SUBPROCESS", "1"),
            ],
        );
    }

    /// Helper run only as a subprocess by `devel_project_target_refused_when_guard_on`: the guard
    /// reads its opt-in from the process environment, which cannot
    /// be set in-process without changing what other tests in the
    /// shared process read. Run directly it does nothing.
    #[test]
    fn devel_project_target_refused_when_guard_on_subprocess_helper() {
        if std::env::var("GEectl_GUARD_SUBPROCESS").as_deref() != Ok("1") {
            return;
        }
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/public/source/openSUSE:Factory/foo/_meta",
            "<package name=\"foo\" project=\"openSUSE:Factory\"><devel project=\"devel:languages:python\" package=\"python-foo\"/></package>",
        );
        let client = ObsClient::new(&http);
        let err = refuse_devel_project_target(
            &client,
            "devel:languages:python",
            "foo",
            "commit",
            DevelGuardBypass::Enforce,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::DevelProjectWrite);
        assert!(err.to_string().contains("devel:languages:python"));
        assert!(err.to_string().contains("commit"));
        assert!(err.to_string().contains("--force"));
    }

    #[test]
    fn devel_project_target_force_bypasses() {
        run_test_in_subprocess(
            "obs::maintenance::tests::devel_project_target_force_bypasses_subprocess_helper",
            &[
                ("GEECTL_GUARD_DEVEL_WRITES", "1"),
                ("GEectl_GUARD_SUBPROCESS", "1"),
            ],
        );
    }

    /// Helper run only as a subprocess by `devel_project_target_force_bypasses`: the guard
    /// reads its opt-in from the process environment, which cannot
    /// be set in-process without changing what other tests in the
    /// shared process read. Run directly it does nothing.
    #[test]
    fn devel_project_target_force_bypasses_subprocess_helper() {
        if std::env::var("GEectl_GUARD_SUBPROCESS").as_deref() != Ok("1") {
            return;
        }
        let http = FakeHttp::new();
        let client = ObsClient::new(&http);
        assert!(refuse_devel_project_target(
            &client,
            "devel:languages:python",
            "foo",
            "upload-file",
            DevelGuardBypass::Bypass,
        )
        .is_ok());
        assert!(http.get_calls().is_empty());
    }

    #[test]
    fn devel_project_target_home_target_allowed() {
        run_test_in_subprocess(
            "obs::maintenance::tests::devel_project_target_home_target_allowed_subprocess_helper",
            &[
                ("GEECTL_GUARD_DEVEL_WRITES", "1"),
                ("GEectl_GUARD_SUBPROCESS", "1"),
            ],
        );
    }

    /// Helper run only as a subprocess by `devel_project_target_home_target_allowed`: the guard
    /// reads its opt-in from the process environment, which cannot
    /// be set in-process without changing what other tests in the
    /// shared process read. Run directly it does nothing.
    #[test]
    fn devel_project_target_home_target_allowed_subprocess_helper() {
        if std::env::var("GEectl_GUARD_SUBPROCESS").as_deref() != Ok("1") {
            return;
        }
        // A home project is never a guard target, even when it is
        // recorded as the package's devel project — the lookup
        // never runs.
        let http = FakeHttp::new();
        let client = ObsClient::new(&http);
        assert!(refuse_devel_project_target(
            &client,
            "home:alice",
            "foo",
            "commit",
            DevelGuardBypass::Enforce,
        )
        .is_ok());
        assert!(http.get_calls().is_empty());
    }

    #[test]
    fn devel_project_target_other_project_allowed() {
        run_test_in_subprocess(
            "obs::maintenance::tests::devel_project_target_other_project_allowed_subprocess_helper",
            &[
                ("GEECTL_GUARD_DEVEL_WRITES", "1"),
                ("GEectl_GUARD_SUBPROCESS", "1"),
            ],
        );
    }

    /// Helper run only as a subprocess by `devel_project_target_other_project_allowed`: the guard
    /// reads its opt-in from the process environment, which cannot
    /// be set in-process without changing what other tests in the
    /// shared process read. Run directly it does nothing.
    #[test]
    fn devel_project_target_other_project_allowed_subprocess_helper() {
        if std::env::var("GEectl_GUARD_SUBPROCESS").as_deref() != Ok("1") {
            return;
        }
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/public/source/openSUSE:Factory/foo/_meta",
            "<package name=\"foo\" project=\"openSUSE:Factory\"><devel project=\"devel:languages:python\" package=\"python-foo\"/></package>",
        );
        let client = ObsClient::new(&http);
        assert!(refuse_devel_project_target(
            &client,
            "devel:tools",
            "foo",
            "commit",
            DevelGuardBypass::Enforce,
        )
        .is_ok());
    }

    #[test]
    fn devel_project_target_no_devel_mapping_allowed() {
        run_test_in_subprocess(
            "obs::maintenance::tests::devel_project_target_no_devel_mapping_allowed_subprocess_helper",
            &[
                ("GEECTL_GUARD_DEVEL_WRITES", "1"),
                ("GEectl_GUARD_SUBPROCESS", "1"),
            ],
        );
    }

    /// Helper run only as a subprocess by `devel_project_target_no_devel_mapping_allowed`: the guard
    /// reads its opt-in from the process environment, which cannot
    /// be set in-process without changing what other tests in the
    /// shared process read. Run directly it does nothing.
    #[test]
    fn devel_project_target_no_devel_mapping_allowed_subprocess_helper() {
        if std::env::var("GEectl_GUARD_SUBPROCESS").as_deref() != Ok("1") {
            return;
        }
        // A package with no devel mapping in Factory (or not in
        // Factory at all) has nothing to protect.
        let http = FakeHttp::new().with_get(
            "https://api.opensuse.org/public/source/openSUSE:Factory/foo/_meta",
            "<package name=\"foo\" project=\"openSUSE:Factory\"></package>",
        );
        let client = ObsClient::new(&http);
        assert!(refuse_devel_project_target(
            &client,
            "devel:languages:python",
            "foo",
            "commit",
            DevelGuardBypass::Enforce,
        )
        .is_ok());
    }

    #[test]
    fn devel_project_target_lookup_failure_is_error() {
        run_test_in_subprocess(
            "obs::maintenance::tests::devel_project_target_lookup_failure_is_error_subprocess_helper",
            &[
                ("GEECTL_GUARD_DEVEL_WRITES", "1"),
                ("GEectl_GUARD_SUBPROCESS", "1"),
            ],
        );
    }

    /// Helper run only as a subprocess by `devel_project_target_lookup_failure_is_error`: the guard
    /// reads its opt-in from the process environment, which cannot
    /// be set in-process without changing what other tests in the
    /// shared process read. Run directly it does nothing.
    #[test]
    fn devel_project_target_lookup_failure_is_error_subprocess_helper() {
        if std::env::var("GEectl_GUARD_SUBPROCESS").as_deref() != Ok("1") {
            return;
        }
        // Any failed lookup other than a 404 stays an error, never
        // a silent allow.
        let http = FakeHttp::new().with_get_error(
            "https://api.opensuse.org/public/source/openSUSE:Factory/foo/_meta",
            ErrorKind::ServerError,
        );
        let client = ObsClient::new(&http);
        let err = refuse_devel_project_target(
            &client,
            "devel:languages:python",
            "foo",
            "commit",
            DevelGuardBypass::Enforce,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ServerError);
    }

    #[test]
    fn devel_project_target_implausible_target_skips_the_guard() {
        run_test_in_subprocess(
            "obs::maintenance::tests::devel_project_target_implausible_target_skips_the_guard_subprocess_helper",
            &[
                ("GEECTL_GUARD_DEVEL_WRITES", "1"),
                ("GEectl_GUARD_SUBPROCESS", "1"),
            ],
        );
    }

    /// Helper run only as a subprocess by `devel_project_target_implausible_target_skips_the_guard`: the guard
    /// reads its opt-in from the process environment, which cannot
    /// be set in-process without changing what other tests in the
    /// shared process read. Run directly it does nothing.
    #[test]
    fn devel_project_target_implausible_target_skips_the_guard_subprocess_helper() {
        if std::env::var("GEectl_GUARD_SUBPROCESS").as_deref() != Ok("1") {
            return;
        }
        // A target that cannot be a devel project never reaches
        // the guard: no Factory lookup runs even with the guard on,
        // so the fake answers nothing and any lookup would fail the
        // test as a transport error.
        for project in [
            "home:alice",
            "branches:openSUSE:Factory",
            "openSUSE:Factory:Staging",
            "openSUSE:Factory:Staging:A",
            "openSUSE:Leap:15.6",
            "openSUSE:Leap:15.6:Update",
            "openSUSE:Backports:SLE-15-SP6",
            "openSUSE:Maintenance:1234",
        ] {
            let http = FakeHttp::new();
            let client = ObsClient::new(&http);
            assert!(
                refuse_devel_project_target(
                    &client,
                    project,
                    "foo",
                    "commit",
                    DevelGuardBypass::Enforce,
                )
                .is_ok(),
                "implausible target {project} must skip the guard"
            );
            assert!(http.get_calls().is_empty());
        }
    }
}
