//! (#2923) Which runtime image a dispatch runs, checked by its OCI version label (#1461) without running it: an
//! unlabeled image is unknown and never runs. The container runs by the checked id, so a re-pointed tag cannot swap in.

use anyhow::{bail, Result};
use darkmux_types::BuildKind;
use std::process::Command;
use std::time::Duration;

pub const RUNTIME_IMAGE_REPO: &str = "darkmux-runtime";

pub const RUNTIME_IMAGE: &str = "darkmux-runtime:latest";

pub const RUNTIME_IMAGE_GHCR_REPO: &str = "ghcr.io/kstrat2001/darkmux-runtime";

pub const RUNTIME_IMAGE_VERSION_LABEL: &str = "org.opencontainers.image.version";

/// A local metadata read answers in milliseconds; a wedged daemon must fail the dispatch, not hang it.
pub const INSPECT_TIMEOUT: Duration = Duration::from_secs(15);

pub fn pinned_runtime_image(host_version: &str) -> String {
    format!("{RUNTIME_IMAGE_GHCR_REPO}:{host_version}")
}

/// Only a development build can be newer than its version's release image. A release is told by the build kind
/// `build.rs` baked, not the display string (#3373, #3420).
pub fn host_dev_build() -> Option<String> {
    dev_build_from(
        &darkmux_types::build_version(),
        env!("CARGO_PKG_VERSION"),
        darkmux_types::build_info().build,
    )
}

fn dev_build_from(build: &str, version: &str, kind: Option<BuildKind>) -> Option<String> {
    (build != version && kind != Some(BuildKind::Release)).then(|| build.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageInspection {
    Absent,
    Present {
        id: String,
        version_label: Option<String>,
    },
    /// Nothing is known, so nothing may run.
    Unreadable(String),
}

pub trait ImageInspector {
    fn inspect(&self, image: &str) -> ImageInspection;
}

pub struct DockerImageInspector {
    pub timeout: Duration,
}

impl Default for DockerImageInspector {
    fn default() -> Self {
        Self {
            timeout: INSPECT_TIMEOUT,
        }
    }
}

fn inspect_command(image: &str) -> std::process::Command {
    let format = format!("{{{{.Id}}}}|{{{{index .Config.Labels \"{RUNTIME_IMAGE_VERSION_LABEL}\"}}}}");
    darkmux_sandbox::DockerBackend::image_inspect(&format, &[image])
}

impl ImageInspector for DockerImageInspector {
    fn inspect(&self, image: &str) -> ImageInspection {
        use crate::bounded_command::{run_bounded, Bounded};
        match run_bounded(inspect_command(image), self.timeout) {
            Bounded::Finished { success: true, stdout, .. } => {
                parse_inspect_line(&String::from_utf8_lossy(&stdout))
            }
            Bounded::Finished { .. } => ImageInspection::Absent,
            Bounded::TimedOut { seconds } => ImageInspection::Unreadable(format!(
                "`docker image inspect {image}` did not answer within {seconds}s"
            )),
            Bounded::Interrupted => {
                ImageInspection::Unreadable(format!("`docker image inspect {image}` was interrupted"))
            }
            Bounded::SpawnFailed(e) => {
                ImageInspection::Unreadable(format!("could not run `docker image inspect`: {e}"))
            }
        }
    }
}

/// (#3419) About 236 MB: ten minutes allows a ~3 Mbit/s link; past that the pull is wedged and the dispatch ends
/// with a remedy.
pub const PULL_TIMEOUT: Duration = Duration::from_secs(600);

/// (#3419) Anonymous first, so Docker Desktop's credential helper (which waits for a GUI session under launchd) is never
/// asked; a refusal retries once with the user's config, a timeout never does (#3422).
pub fn pull_public_image(image: &str, timeout: Duration) -> Result<()> {
    let deadline = std::time::Instant::now() + timeout;
    let anonymous_refusal = match anonymous_attempt(image, deadline, timeout)? {
        Some(Ok(())) => return Ok(()),
        Some(Err(why)) => Some(why),
        None => None,
    };
    run_pull(darkmux_sandbox::DockerBackend::pull(image), image, deadline, timeout)?.map_err(|why| match anonymous_refusal {
        Some(anon) => anyhow::anyhow!("`docker pull {image}` failed: {why} (anonymously: {anon})"),
        None => anyhow::anyhow!("`docker pull {image}` failed: {why}"),
    })
}

/// `None` when skipped: no `DOCKER_HOST` and no context endpoint, where a default socket may be another daemon.
fn anonymous_attempt(
    image: &str,
    deadline: std::time::Instant,
    budget: Duration,
) -> Result<Option<std::result::Result<(), String>>> {
    // An empty DOCKER_HOST is unset to the docker CLI, which then uses the context, so it is unset here too (#3422).
    let host = match std::env::var_os("DOCKER_HOST").filter(|v| !v.is_empty()) {
        Some(_) => None,
        None => match context_endpoint() {
            Some(h) => Some(h),
            None => return Ok(None),
        },
    };
    let anon = anonymous_docker_config(image)?;
    let mut cmd = darkmux_sandbox::DockerBackend::pull(image);
    cmd.env("DOCKER_CONFIG", anon.path());
    if let Some(h) = &host {
        cmd.env("DOCKER_HOST", h);
    }
    run_pull(cmd, image, deadline, budget).map(Some)
}

/// (#3422) An empty config still falls back to a default helper; a registry under `auths` with no credentials reads as
/// "no login" without calling one.
fn anonymous_docker_config(image: &str) -> Result<tempfile::TempDir> {
    let dir = tempfile::TempDir::new()?;
    let config = serde_json::json!({ "auths": { registry_of(image): {} } });
    std::fs::write(dir.path().join("config.json"), config.to_string())?;
    Ok(dir)
}

/// A host when it has a `.` or `:`, or is `localhost`; else Docker Hub's legacy key.
fn registry_of(image: &str) -> String {
    match image.split_once('/') {
        Some((first, _)) if first.contains('.') || first.contains(':') || first == "localhost" => first.to_string(),
        _ => "https://index.docker.io/v1/".to_string(),
    }
}

/// Reading a context never touches the credential store.
fn context_endpoint() -> Option<String> {
    use crate::bounded_command::{run_bounded, Bounded};
    match run_bounded(darkmux_sandbox::DockerBackend::context_host(), INSPECT_TIMEOUT) {
        Bounded::Finished { success: true, stdout, .. } => {
            let host = String::from_utf8_lossy(&stdout).trim().to_string();
            (!host.is_empty()).then_some(host)
        }
        _ => None,
    }
}

/// `Ok(Err(stderr))` docker refused it; `Err` for an attempt that never finished.
fn run_pull(
    cmd: Command,
    image: &str,
    deadline: std::time::Instant,
    budget: Duration,
) -> Result<std::result::Result<(), String>> {
    use crate::bounded_command::{run_bounded, Bounded};
    let left = deadline.saturating_duration_since(std::time::Instant::now());
    let outcome = if left.is_zero() { Bounded::TimedOut { seconds: 0 } } else { run_bounded(cmd, left) };
    match outcome {
        Bounded::Finished { success: true, .. } => Ok(Ok(())),
        Bounded::Finished { stderr, .. } => Ok(Err(String::from_utf8_lossy(&stderr).trim().to_string())),
        Bounded::TimedOut { .. } => bail!(
            "`docker pull {image}` did not finish within {}s. Pull it once from a logged-in \
             shell, `docker pull {image}`, then retry",
            budget.as_secs()
        ),
        Bounded::Interrupted => bail!("`docker pull {image}` was interrupted"),
        Bounded::SpawnFailed(e) => bail!("could not run `docker pull {image}`: {e}"),
    }
}

/// An answer with no id is not usable: nothing could be run by it.
pub fn parse_inspect_line(stdout: &str) -> ImageInspection {
    let line = stdout.trim();
    let (id, label) = line.split_once('|').unwrap_or((line, ""));
    let id = id.trim();
    if id.is_empty() {
        return ImageInspection::Unreadable(format!(
            "`docker image inspect` printed no image id (got {line:?})"
        ));
    }
    ImageInspection::Present {
        id: id.to_string(),
        version_label: parse_version_label(label),
    }
}

/// Docker prints an empty line for a null label map and `<no value>` for a missing key; both mean unlabeled.
pub fn parse_version_label(stdout: &str) -> Option<String> {
    let s = stdout.trim();
    (!s.is_empty() && s != "<no value>").then(|| s.to_string())
}

/// The tag separator is the last `:` after the last `/`, so a registry port is not mistaken for one.
pub fn repository_and_tag(image: &str) -> (&str, Option<&str>) {
    let name = image.split('@').next().unwrap_or(image);
    let slash = name.rfind('/').map_or(0, |i| i + 1);
    match name[slash..].rfind(':') {
        Some(i) => (&name[..slash + i], Some(&name[slash + i + 1..])),
        None => (name, None),
    }
}

/// (#703) Any tag of the local repository, or the GHCR one: these run directly; anything else gets the runtime injected.
pub fn is_darkmux_runtime_ref(image: &str) -> bool {
    let (repo, _) = repository_and_tag(image);
    repo == RUNTIME_IMAGE_REPO || repo == RUNTIME_IMAGE_GHCR_REPO
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageVerdict {
    Matches,
    Mismatch { built_for: String },
    Unknown,
}

/// (#2923) Only the label can declare a match; an unlabeled GHCR tag at another version only explains a mismatch.
pub fn image_verdict(image: &str, version_label: Option<&str>, host_version: &str) -> ImageVerdict {
    match version_label {
        Some(v) if v == host_version => ImageVerdict::Matches,
        Some(v) => ImageVerdict::Mismatch { built_for: v.to_string() },
        None => match repository_and_tag(image) {
            (repo, Some(t)) if repo == RUNTIME_IMAGE_GHCR_REPO && t != "latest" && t != host_version => {
                ImageVerdict::Mismatch { built_for: t.to_string() }
            }
            _ => ImageVerdict::Unknown,
        },
    }
}

pub fn describe_non_match(image: &str, verdict: &ImageVerdict) -> String {
    match verdict {
        ImageVerdict::Mismatch { built_for } => {
            format!("`{image}` was built for darkmux {built_for}")
        }
        _ => format!(
            "`{image}` carries no version label ({RUNTIME_IMAGE_VERSION_LABEL}), so darkmux \
             cannot tell which darkmux it was built for"
        ),
    }
}

/// A GHCR ref is never rebuilt locally, and a digest ref has no tag, so both fall back to the dev tag.
pub fn rebuild_command(image: &str, host_version: &str) -> String {
    let (repo, tag) = repository_and_tag(image);
    let target = match tag {
        Some(t) if repo == RUNTIME_IMAGE_REPO => format!("{repo}:{t}"),
        _ => RUNTIME_IMAGE.to_string(),
    };
    format!(
        "docker build --build-arg DARKMUX_VERSION={host_version} -f runtime/Dockerfile -t {target} ."
    )
}

pub fn mismatch_refusal(image: &str, verdict: &ImageVerdict, host_version: &str) -> String {
    let pinned = pinned_runtime_image(host_version);
    format!(
        "refusing to dispatch: runtime image {}; this darkmux is {host_version}. A runtime \
         built for another darkmux fails mid-dispatch (`unknown flag: …`) or behaves \
         differently, so it is not run (#2923).\n\
         Fix, one of:\n  \
         - use the version-pinned image: `docker pull {pinned}`, and name it (or drop \
         `--image`)\n  \
         - rebuild from a darkmux {host_version} source checkout: `{}`",
        describe_non_match(image, verdict),
        rebuild_command(image, host_version),
    )
}

pub fn skipped_latest_notice(verdict: &ImageVerdict, host_version: &str) -> String {
    format!(
        "darkmux dispatch: local {}; this darkmux is {host_version}: not using it; \
         running the version-pinned `{}` instead (#2923). Rebuild it with `{}`, or remove it \
         with `docker rmi {RUNTIME_IMAGE}`.",
        describe_non_match(RUNTIME_IMAGE, verdict),
        pinned_runtime_image(host_version),
        rebuild_command(RUNTIME_IMAGE, host_version),
    )
}

/// That image was built from the release commit, and this binary was not.
pub fn dev_build_notice(dev_build: &str, host_version: &str) -> String {
    format!(
        "darkmux dispatch: this is a development build ({dev_build}), and it is running the \
         RELEASE runtime image `{}`, which may predate this source tree. To run a runtime built \
         from this checkout, run `{}` in it (#2923).",
        pinned_runtime_image(host_version),
        rebuild_command(RUNTIME_IMAGE, host_version),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedImage {
    pub reference: String,
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultImagePlan {
    pub image: String,
    /// `None` exactly when `needs_pull`.
    pub id: Option<String>,
    pub needs_pull: bool,
    /// So the operator learns why their local build was not used.
    pub skipped_latest: Option<String>,
    pub dev_build_note: Option<String>,
}

fn unreadable(image: &str, why: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "refusing to dispatch: could not check the runtime image `{image}`: {why}. darkmux does \
         not run a runtime image it cannot check (#2923); `darkmux doctor` reports Docker's \
         health."
    )
}

/// (#2923) A local `:latest` only when its version matches; a present pinned image that does not match is refused.
pub fn plan_default_image(
    inspector: &dyn ImageInspector,
    host_version: &str,
    dev_build: Option<&str>,
) -> Result<DefaultImagePlan> {
    let mut skipped_latest = None;
    match inspector.inspect(RUNTIME_IMAGE) {
        ImageInspection::Present { id, version_label } => {
            match image_verdict(RUNTIME_IMAGE, version_label.as_deref(), host_version) {
                ImageVerdict::Matches => {
                    return Ok(DefaultImagePlan {
                        image: RUNTIME_IMAGE.to_string(),
                        id: Some(id),
                        needs_pull: false,
                        skipped_latest: None,
                        dev_build_note: None,
                    });
                }
                other => skipped_latest = Some(skipped_latest_notice(&other, host_version)),
            }
        }
        ImageInspection::Unreadable(why) => return Err(unreadable(RUNTIME_IMAGE, &why)),
        ImageInspection::Absent => {}
    }
    let pinned = pinned_runtime_image(host_version);
    let dev_build_note = dev_build.map(|b| dev_build_notice(b, host_version));
    match inspector.inspect(&pinned) {
        ImageInspection::Absent => Ok(DefaultImagePlan {
            image: pinned,
            id: None,
            needs_pull: true,
            skipped_latest,
            dev_build_note,
        }),
        ImageInspection::Unreadable(why) => Err(unreadable(&pinned, &why)),
        ImageInspection::Present { id, version_label } => {
            match image_verdict(&pinned, version_label.as_deref(), host_version) {
                ImageVerdict::Matches => Ok(DefaultImagePlan {
                    image: pinned,
                    id: Some(id),
                    needs_pull: false,
                    skipped_latest,
                    dev_build_note,
                }),
                other => bail!(mismatch_refusal(&pinned, &other, host_version)),
            }
        }
    }
}

/// `pull` and `notice` are seams so the whole sequence is testable without Docker.
pub fn resolve_default_image(
    inspector: &dyn ImageInspector,
    host_version: &str,
    dev_build: Option<&str>,
    pull: &dyn Fn(&str) -> Result<()>,
    notice: &dyn Fn(&str),
) -> Result<ResolvedImage> {
    let plan = plan_default_image(inspector, host_version, dev_build)?;
    for msg in plan.skipped_latest.iter().chain(plan.dev_build_note.iter()) {
        notice(msg);
    }
    let id = match plan.id {
        Some(id) => id,
        None => {
            if let Err(e) = pull(&plan.image) {
                // When a local `:latest` was skipped to get here, say so: the operator sees a present image and a failed dispatch.
                return Err(match &plan.skipped_latest {
                    Some(skipped) => e.context(format!(
                        "no runtime image for darkmux {host_version} is available: the local \
                         one was skipped and the pull failed.\n{skipped}"
                    )),
                    None => e,
                });
            }
            verify_present_image(inspector, &plan.image, host_version)?
        }
    };
    Ok(ResolvedImage {
        reference: plan.image,
        id,
    })
}

pub fn verify_present_image(
    inspector: &dyn ImageInspector,
    image: &str,
    host_version: &str,
) -> Result<String> {
    match inspector.inspect(image) {
        ImageInspection::Absent => bail!(
            "runtime image `{image}` is not present locally, and darkmux does not run a runtime \
             image it cannot check first (#2923). Pull the version-pinned one with `docker pull \
             {}`, or build one with `{}`.",
            pinned_runtime_image(host_version),
            rebuild_command(image, host_version),
        ),
        ImageInspection::Unreadable(why) => Err(unreadable(image, &why)),
        ImageInspection::Present { id, version_label } => {
            match image_verdict(image, version_label.as_deref(), host_version) {
                ImageVerdict::Matches => Ok(id),
                other => bail!(mismatch_refusal(image, &other, host_version)),
            }
        }
    }
}

/// The pinned ref for this host is pulled when absent; any other explicit ref must already be present and match.
pub fn resolve_explicit_image(
    inspector: &dyn ImageInspector,
    image: &str,
    host_version: &str,
    pull: &dyn Fn(&str) -> Result<()>,
) -> Result<ResolvedImage> {
    if image == pinned_runtime_image(host_version)
        && inspector.inspect(image) == ImageInspection::Absent
    {
        pull(image)?;
    }
    let id = verify_present_image(inspector, image, host_version)?;
    Ok(ResolvedImage {
        reference: image.to_string(),
        id,
    })
}

/// For `dispatch_internal`'s tests, which must never reach the host's Docker.
#[cfg(test)]
pub(crate) struct UnitTestMatchingLatest;

#[cfg(test)]
impl ImageInspector for UnitTestMatchingLatest {
    fn inspect(&self, image: &str) -> ImageInspection {
        if image == RUNTIME_IMAGE {
            ImageInspection::Present {
                id: "sha256:unit-test-runtime".into(),
                version_label: Some(env!("CARGO_PKG_VERSION").into()),
            }
        } else {
            ImageInspection::Absent
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    /// `pull` inserts what the registry would serve for a ref.
    #[derive(Default)]
    struct FakeImages {
        present: RefCell<HashMap<String, Option<String>>>,
        registry: HashMap<String, Option<String>>,
        pulls: RefCell<Vec<String>>,
        unreadable: std::collections::HashSet<String>,
    }

    impl FakeImages {
        fn with(mut self, image: &str, label: Option<&str>) -> Self {
            self.present
                .get_mut()
                .insert(image.to_string(), label.map(String::from));
            self
        }
        fn serving(mut self, image: &str, label: Option<&str>) -> Self {
            self.registry.insert(image.to_string(), label.map(String::from));
            self
        }
        fn pull(&self, image: &str) -> Result<()> {
            self.pulls.borrow_mut().push(image.to_string());
            match self.registry.get(image) {
                Some(label) => {
                    self.present
                        .borrow_mut()
                        .insert(image.to_string(), label.clone());
                    Ok(())
                }
                None => bail!("failed to pull the runtime image `{image}`"),
            }
        }
    }

    impl ImageInspector for FakeImages {
        fn inspect(&self, image: &str) -> ImageInspection {
            if self.unreadable.contains(image) {
                return ImageInspection::Unreadable("timed out".into());
            }
            match self.present.borrow().get(image) {
                Some(label) => ImageInspection::Present {
                    id: fake_id(image),
                    version_label: label.clone(),
                },
                None => ImageInspection::Absent,
            }
        }
    }

    fn fake_id(image: &str) -> String {
        format!("sha256:id-of-{image}")
    }

    const HOST: &str = "3.13.0";

    fn pinned() -> String {
        pinned_runtime_image(HOST)
    }

    fn resolve_as(f: &FakeImages, dev_build: Option<&str>) -> (Result<String>, Vec<String>) {
        let notices = RefCell::new(Vec::new());
        let r = resolve_default_image(f, HOST, dev_build, &|i| f.pull(i), &|m| {
            notices.borrow_mut().push(m.to_string())
        });
        // Every resolution runs by the id it checked.
        if let Ok(ok) = &r {
            assert_eq!(ok.id, fake_id(&ok.reference), "runs by the checked id");
        }
        (r.map(|ok| ok.reference), notices.into_inner())
    }

    fn resolve(f: &FakeImages) -> (Result<String>, Vec<String>) {
        resolve_as(f, None)
    }


    #[test]
    fn an_unlabeled_local_latest_does_not_shadow_the_pinned_image() {
        // A stale `docker build` with no build-arg, next to the pinned image for this host (#2923).
        let f = FakeImages::default()
            .with(RUNTIME_IMAGE, None)
            .with(&pinned(), Some(HOST));
        let (r, notices) = resolve(&f);
        assert_eq!(r.unwrap(), pinned());
        assert!(f.pulls.borrow().is_empty(), "the pinned image was present");
        assert_eq!(notices.len(), 1, "skipping a present local build is said out loud");
        assert!(notices[0].contains("no version label"), "{}", notices[0]);
        assert!(notices[0].contains(HOST), "{}", notices[0]);
    }

    #[test]
    fn an_older_labeled_local_latest_is_skipped_naming_both_versions() {
        let f = FakeImages::default()
            .with(RUNTIME_IMAGE, Some("3.12.0"))
            .with(&pinned(), Some(HOST));
        let (r, notices) = resolve(&f);
        assert_eq!(r.unwrap(), pinned());
        assert!(notices[0].contains("3.12.0") && notices[0].contains(HOST), "{}", notices[0]);
        assert!(
            notices[0].contains(&format!("--build-arg DARKMUX_VERSION={HOST}")),
            "{}",
            notices[0]
        );
    }

    #[test]
    fn a_matching_local_latest_is_preferred_as_before() {
        let f = FakeImages::default()
            .with(RUNTIME_IMAGE, Some(HOST))
            .with(&pinned(), Some(HOST));
        let (r, notices) = resolve(&f);
        assert_eq!(r.unwrap(), RUNTIME_IMAGE);
        assert!(notices.is_empty(), "{notices:?}");
    }

    #[test]
    fn a_skipped_local_latest_and_an_absent_pin_pulls_the_pin() {
        let f = FakeImages::default()
            .with(RUNTIME_IMAGE, None)
            .serving(&pinned(), Some(HOST));
        let (r, _) = resolve(&f);
        assert_eq!(r.unwrap(), pinned());
        assert_eq!(*f.pulls.borrow(), vec![pinned()]);
    }

    #[test]
    fn a_failed_pull_after_a_skip_refuses_naming_both_versions_and_the_fix() {
        let f = FakeImages::default().with(RUNTIME_IMAGE, Some("3.12.0"));
        let (r, _) = resolve(&f);
        let msg = format!("{:#}", r.unwrap_err());
        assert!(msg.contains("3.12.0"), "{msg}");
        assert!(msg.contains(HOST), "{msg}");
        assert!(msg.contains(&format!("DARKMUX_VERSION={HOST}")), "{msg}");
        assert!(msg.contains("failed to pull"), "the pull's own cause survives: {msg}");
    }

    #[test]
    fn nothing_local_pulls_the_pin_without_a_notice() {
        let f = FakeImages::default().serving(&pinned(), Some(HOST));
        let (r, notices) = resolve(&f);
        assert_eq!(r.unwrap(), pinned());
        assert!(notices.is_empty());
    }

    #[test]
    fn a_pulled_image_is_verified_before_it_runs() {
        // A mistagged publish: the label names another version.
        let f = FakeImages::default().serving(&pinned(), Some("3.12.0"));
        let (r, _) = resolve(&f);
        let msg = r.unwrap_err().to_string();
        assert!(msg.contains("refusing to dispatch"), "{msg}");
        assert!(msg.contains("3.12.0"), "{msg}");
    }

    #[test]
    fn a_present_pin_whose_label_contradicts_its_tag_is_refused() {
        let f = FakeImages::default().with(&pinned(), Some("3.12.0"));
        let msg = plan_default_image(&f, HOST, None).unwrap_err().to_string();
        assert!(msg.contains("3.12.0") && msg.contains(HOST), "{msg}");
    }

    #[test]
    fn an_unlabeled_image_at_the_pinned_tag_is_refused_not_trusted_by_its_tag() {
        // (#2923) Every published image carries the label, so an unlabeled one at this tag cannot vouch for itself.
        let f = FakeImages::default().with(&pinned(), None);
        let msg = plan_default_image(&f, HOST, None).unwrap_err().to_string();
        assert!(msg.contains("no version label"), "{msg}");
    }

    #[test]
    fn a_development_build_is_told_it_runs_the_release_image() {
        let f = FakeImages::default().with(&pinned(), Some(HOST));
        let (r, notices) = resolve_as(&f, Some("3.13.0 (2c3ee0fdd✱)"));
        assert_eq!(r.unwrap(), pinned());
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].contains("development build (3.13.0 (2c3ee0fdd✱))"), "{}", notices[0]);
        assert!(notices[0].contains("may predate this source tree"), "{}", notices[0]);
        assert!(
            notices[0].contains(&format!("--build-arg DARKMUX_VERSION={HOST} -f runtime/Dockerfile -t darkmux-runtime:latest .")),
            "{}",
            notices[0]
        );
    }

    #[test]
    fn a_development_build_with_its_own_matching_image_is_not_nagged() {
        let f = FakeImages::default()
            .with(RUNTIME_IMAGE, Some(HOST))
            .with(&pinned(), Some(HOST));
        let (r, notices) = resolve_as(&f, Some("3.13.0 (2c3ee0fdd)"));
        assert_eq!(r.unwrap(), RUNTIME_IMAGE);
        assert!(notices.is_empty(), "{notices:?}");
    }

    #[test]
    fn only_a_git_build_counts_as_a_development_build() {
        let release = Some(BuildKind::Release);
        let dev = Some(BuildKind::Dev);
        assert_eq!(dev_build_from("3.13.0 (release)", "3.13.0", release), None);
        assert_eq!(dev_build_from("3.13.0", "3.13.0", None), None);
        assert_eq!(
            dev_build_from("3.13.0 (2c3ee0fdd✱)", "3.13.0", dev).as_deref(),
            Some("3.13.0 (2c3ee0fdd✱)")
        );
    }

    #[test]
    fn a_release_build_that_names_its_commit_is_not_a_development_build() {
        assert_eq!(dev_build_from("5.9.1 (release d85aab9)", "5.9.1", Some(BuildKind::Release)), None);
    }

    #[test]
    fn this_binary_reports_its_own_build_string_as_a_development_build() {
        let build = darkmux_types::build_version();
        let tagged = build.len() > env!("CARGO_PKG_VERSION").len();
        let release = darkmux_types::build_info().build == Some(BuildKind::Release);
        let want = (tagged && !release).then(|| build.clone());
        assert_eq!(host_dev_build(), want, "build = {build}");
    }

    #[test]
    fn an_image_that_cannot_be_inspected_is_refused_and_nothing_is_pulled() {
        let mut f = FakeImages::default().serving(&pinned(), Some(HOST));
        f.unreadable.insert(RUNTIME_IMAGE.to_string());
        let (r, _) = resolve(&f);
        let msg = r.unwrap_err().to_string();
        assert!(msg.contains("could not check") && msg.contains("timed out"), "{msg}");
        assert!(f.pulls.borrow().is_empty(), "a wedged docker is not a reason to pull");
    }

    #[test]
    #[serial_test::serial] // mutates PATH
    fn a_docker_inspect_that_hangs_is_bounded_and_unreadable() {
        let dir = tempfile::TempDir::new().unwrap();
        let docker = dir.path().join("docker");
        std::fs::write(&docker, "#!/bin/sh\nexec sleep 30\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let prev = std::env::var("PATH").ok();
        // SAFETY: #[serial].
        unsafe {
            std::env::set_var("PATH", format!("{}:{}", dir.path().display(), prev.clone().unwrap_or_default()))
        };
        let started = std::time::Instant::now();
        let got = DockerImageInspector {
            timeout: Duration::from_millis(300),
        }
        .inspect(RUNTIME_IMAGE);
        let took = started.elapsed();
        unsafe {
            match prev {
                Some(p) => std::env::set_var("PATH", p),
                None => std::env::remove_var("PATH"),
            }
        }
        assert!(matches!(got, ImageInspection::Unreadable(_)), "{got:?}");
        assert!(took < Duration::from_secs(10), "bounded, took {took:?}");
    }

    /// `context inspect` answers `unix:///fake.sock`; `pull` runs `pull_body`. Restores PATH on drop.
    struct FakeDocker {
        _dir: tempfile::TempDir,
        prev_path: Option<String>,
        prev_host: Option<String>,
        prev_config: Option<String>,
    }

    impl FakeDocker {
        fn install(pull_body: &str) -> Self {
            Self::install_with("echo unix:///fake.sock; exit 0", pull_body)
        }

        fn install_with(context_body: &str, pull_body: &str) -> Self {
            let dir = tempfile::TempDir::new().unwrap();
            let docker = dir.path().join("docker");
            let script = format!(
                "#!/bin/sh\ncase \"$1\" in\n  context) {context_body};;\n  pull)\n{pull_body}\n;;\nesac\nexit 2\n"
            );
            std::fs::write(&docker, script).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            let prev_path = std::env::var("PATH").ok();
            let prev_host = std::env::var("DOCKER_HOST").ok();
            let prev_config = std::env::var("DOCKER_CONFIG").ok();
            // SAFETY: every caller is #[serial]. The developer's own
            // DOCKER_HOST / DOCKER_CONFIG must not decide what the fake sees.
            unsafe {
                std::env::set_var("PATH", format!("{}:{}", dir.path().display(), prev_path.clone().unwrap_or_default()));
                std::env::remove_var("DOCKER_HOST");
                std::env::remove_var("DOCKER_CONFIG");
            };
            Self { _dir: dir, prev_path, prev_host, prev_config }
        }
    }

    impl Drop for FakeDocker {
        fn drop(&mut self) {
            // SAFETY: #[serial].
            unsafe {
                for (key, prev) in [
                    ("PATH", self.prev_path.take()),
                    ("DOCKER_HOST", self.prev_host.take()),
                    ("DOCKER_CONFIG", self.prev_config.take()),
                ] {
                    match prev {
                        Some(v) => std::env::set_var(key, v),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
    }

    /// Anything but an anonymous pull hangs, as Docker Desktop's credential helper does under launchd.
    const PULL_OK_ONLY_IF_ANONYMOUS: &str = "    c=\"$DOCKER_CONFIG/config.json\"\n    if [ -n \"$DOCKER_CONFIG\" ] && grep -q '\"ghcr.io\"' \"$c\" 2>/dev/null && ! grep -q credsStore \"$c\" \\\n       && [ \"$DOCKER_HOST\" = unix:///fake.sock ]; then exit 0; fi\n    sleep 30; exit 1";

    fn ghcr_image() -> String {
        pinned_runtime_image("5.9.1")
    }

    #[test]
    #[serial_test::serial] // mutates PATH
    fn the_runtime_image_is_pulled_anonymously_without_the_users_credential_helper() {
        let _fake = FakeDocker::install(PULL_OK_ONLY_IF_ANONYMOUS);
        let started = std::time::Instant::now();
        let got = pull_public_image(&ghcr_image(), Duration::from_secs(5));
        assert!(got.is_ok(), "{got:?}");
        assert!(started.elapsed() < Duration::from_secs(4), "took {:?}", started.elapsed());
    }

    #[test]
    #[serial_test::serial] // mutates PATH
    fn a_pull_that_never_answers_is_bounded_and_names_the_remedy() {
        let _fake = FakeDocker::install("    sleep 30; exit 1");
        let started = std::time::Instant::now();
        let image = ghcr_image();
        let msg = pull_public_image(&image, Duration::from_millis(400)).unwrap_err().to_string();
        assert!(started.elapsed() < Duration::from_secs(10), "took {:?}", started.elapsed());
        assert!(msg.contains("did not finish") && msg.contains(&format!("docker pull {image}")), "{msg}");
    }

    #[test]
    #[serial_test::serial] // mutates PATH
    fn a_refused_anonymous_pull_falls_back_to_the_users_docker_config() {
        let _fake = FakeDocker::install("    if [ -z \"$DOCKER_CONFIG\" ]; then exit 0; fi\n    exit 1");
        let got = pull_public_image(&ghcr_image(), Duration::from_secs(5));
        assert!(got.is_ok(), "{got:?}");
    }

    #[test]
    #[serial_test::serial] // mutates PATH
    fn an_anonymous_pull_that_times_out_is_not_retried_with_the_users_config() {
        let _fake = FakeDocker::install("    if [ -n \"$DOCKER_CONFIG\" ]; then sleep 30; exit 1; fi\n    exit 0");
        let got = pull_public_image(&ghcr_image(), Duration::from_millis(400));
        let msg = got.unwrap_err().to_string();
        assert!(msg.contains("did not finish"), "{msg}");
    }

    #[test]
    #[serial_test::serial] // mutates PATH
    fn the_anonymous_attempt_and_the_fallback_share_one_time_budget() {
        let _fake = FakeDocker::install("    if [ -n \"$DOCKER_CONFIG\" ]; then sleep 1.5; exit 1; fi\n    sleep 30; exit 1");
        let started = std::time::Instant::now();
        let got = pull_public_image(&ghcr_image(), Duration::from_secs(2));
        let took = started.elapsed();
        assert!(got.unwrap_err().to_string().contains("did not finish"));
        assert!(took < Duration::from_millis(2900), "took {took:?}: the fallback got a fresh budget");
    }

    #[test]
    #[serial_test::serial] // mutates PATH
    fn with_no_known_endpoint_the_anonymous_attempt_is_skipped() {
        let _fake = FakeDocker::install_with("exit 1", "    if [ -n \"$DOCKER_CONFIG\" ]; then sleep 30; exit 1; fi\n    exit 0");
        // Generous: the budget also covers the fake context lookup, which a loaded test host can make slow.
        let got = pull_public_image(&ghcr_image(), Duration::from_secs(5));
        assert!(got.is_ok(), "{got:?}");
    }

    #[test]
    #[serial_test::serial] // mutates PATH and DOCKER_HOST
    fn an_empty_docker_host_still_uses_the_context_endpoint() {
        let _fake = FakeDocker::install(PULL_OK_ONLY_IF_ANONYMOUS);
        // SAFETY: #[serial]; FakeDocker's drop restores DOCKER_HOST.
        unsafe { std::env::set_var("DOCKER_HOST", "") };
        let got = pull_public_image(&ghcr_image(), Duration::from_secs(5));
        assert!(got.is_ok(), "{got:?}");
    }

    #[test]
    fn the_anonymous_config_names_the_images_registry() {
        assert_eq!(registry_of("ghcr.io/kstrat2001/darkmux-runtime:5.9.1"), "ghcr.io");
        assert_eq!(registry_of("localhost:5000/darkmux-runtime:1"), "localhost:5000");
        assert_eq!(registry_of("ubuntu:24.04"), "https://index.docker.io/v1/");
        assert_eq!(registry_of("library/ubuntu"), "https://index.docker.io/v1/");
    }

    #[test]
    fn an_inspect_answer_with_no_id_is_not_usable() {
        assert!(matches!(parse_inspect_line("\n"), ImageInspection::Unreadable(_)));
        assert!(matches!(parse_inspect_line("|3.13.0\n"), ImageInspection::Unreadable(_)));
        assert_eq!(
            parse_inspect_line("sha256:abc|3.13.0\n"),
            ImageInspection::Present { id: "sha256:abc".into(), version_label: Some("3.13.0".into()) }
        );
        assert_eq!(
            parse_inspect_line("sha256:abc|\n"),
            ImageInspection::Present { id: "sha256:abc".into(), version_label: None }
        );
        assert_eq!(
            parse_inspect_line("sha256:abc|<no value>\n"),
            ImageInspection::Present { id: "sha256:abc".into(), version_label: None }
        );
    }

    #[test]
    fn the_inspect_prints_the_id_and_version_label_the_parser_reads() {
        let cmd = inspect_command("darkmux-runtime:latest");
        let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(
            args,
            vec![
                "image",
                "inspect",
                "--format",
                "{{.Id}}|{{index .Config.Labels \"org.opencontainers.image.version\"}}",
                "--",
                "darkmux-runtime:latest",
            ]
        );
    }


    fn explicit(f: &FakeImages, image: &str) -> Result<String> {
        resolve_explicit_image(f, image, HOST, &|i| f.pull(i)).map(|r| {
            assert_eq!(r.id, fake_id(image), "runs by the checked id");
            r.reference
        })
    }

    #[test]
    fn an_explicit_rc_tag_that_matches_runs() {
        let f = FakeImages::default().with("darkmux-runtime:4.0-rc", Some(HOST));
        assert_eq!(explicit(&f, "darkmux-runtime:4.0-rc").unwrap(), "darkmux-runtime:4.0-rc");
    }

    #[test]
    fn an_explicit_unlabeled_rc_tag_is_refused_with_the_rebuild_for_that_tag() {
        let f = FakeImages::default().with("darkmux-runtime:4.0-rc", None);
        let msg = explicit(&f, "darkmux-runtime:4.0-rc").unwrap_err().to_string();
        assert!(msg.contains("refusing to dispatch"), "{msg}");
        assert!(msg.contains("`darkmux-runtime:4.0-rc`"), "names the image: {msg}");
        assert!(msg.contains("no version label"), "{msg}");
        assert!(
            msg.contains(&format!(
                "docker build --build-arg DARKMUX_VERSION={HOST} -f runtime/Dockerfile -t darkmux-runtime:4.0-rc ."
            )),
            "{msg}"
        );
        assert!(msg.contains(&format!("docker pull {}", pinned())), "{msg}");
    }

    #[test]
    fn an_explicit_mismatched_tag_is_refused_naming_both_versions() {
        let f = FakeImages::default().with("darkmux-runtime:latest", Some("3.12.0"));
        let msg = explicit(&f, "darkmux-runtime:latest").unwrap_err().to_string();
        assert!(msg.contains("3.12.0") && msg.contains(HOST), "{msg}");
    }

    #[test]
    fn an_explicit_older_ghcr_tag_is_refused_by_its_tag() {
        let f = FakeImages::default().with("ghcr.io/kstrat2001/darkmux-runtime:3.9.0", None);
        let msg = explicit(&f, "ghcr.io/kstrat2001/darkmux-runtime:3.9.0")
            .unwrap_err()
            .to_string();
        assert!(msg.contains("built for darkmux 3.9.0"), "{msg}");
    }

    #[test]
    fn an_explicit_absent_non_pinned_image_is_refused_not_pulled() {
        let f = FakeImages::default().serving("darkmux-runtime:4.0-rc", Some(HOST));
        let msg = explicit(&f, "darkmux-runtime:4.0-rc").unwrap_err().to_string();
        assert!(msg.contains("not present locally"), "{msg}");
        assert!(f.pulls.borrow().is_empty(), "never pull an unverifiable ref");
    }

    #[test]
    fn an_explicit_absent_pin_is_pulled_then_verified() {
        let f = FakeImages::default().serving(&pinned(), Some(HOST));
        assert_eq!(explicit(&f, &pinned()).unwrap(), pinned());
        assert_eq!(*f.pulls.borrow(), vec![pinned()]);
    }


    #[test]
    fn darkmux_runtime_refs_are_recognized_by_repository_not_by_one_tag() {
        assert!(is_darkmux_runtime_ref(RUNTIME_IMAGE));
        assert!(is_darkmux_runtime_ref("darkmux-runtime:4.0-rc"));
        assert!(is_darkmux_runtime_ref("darkmux-runtime"));
        assert!(is_darkmux_runtime_ref("darkmux-runtime@sha256:abc"));
        assert!(is_darkmux_runtime_ref(&pinned()));
        assert!(!is_darkmux_runtime_ref("darkmux-runtime-bun:local"));
        assert!(!is_darkmux_runtime_ref("ghcr.io/kstrat2001/darkmux-runtime-evil:latest"));
        assert!(!is_darkmux_runtime_ref("rust:slim"));
        assert!(!is_darkmux_runtime_ref("someone/darkmux-runtime:latest"));
    }

    #[test]
    fn a_registry_port_is_not_a_tag() {
        assert_eq!(
            repository_and_tag("localhost:5000/darkmux-runtime"),
            ("localhost:5000/darkmux-runtime", None)
        );
        assert_eq!(
            repository_and_tag("localhost:5000/darkmux-runtime:x"),
            ("localhost:5000/darkmux-runtime", Some("x"))
        );
    }

    #[test]
    fn a_ghcr_tag_explains_a_mismatch_but_never_declares_a_match() {
        let v = |image: &str, label: Option<&str>| image_verdict(image, label, "3.13.0");
        assert_eq!(v("darkmux-runtime:3.13.0", None), ImageVerdict::Unknown);
        assert_eq!(v("ghcr.io/kstrat2001/darkmux-runtime:latest", None), ImageVerdict::Unknown);
        assert_eq!(v("ghcr.io/kstrat2001/darkmux-runtime:3.13.0", None), ImageVerdict::Unknown);
        assert_eq!(
            v("ghcr.io/kstrat2001/darkmux-runtime:3.9.0", None),
            ImageVerdict::Mismatch { built_for: "3.9.0".into() }
        );
        assert_eq!(
            v("ghcr.io/kstrat2001/darkmux-runtime:3.13.0", Some("3.12.0")),
            ImageVerdict::Mismatch { built_for: "3.12.0".into() }
        );
        assert_eq!(v("darkmux-runtime:anything", Some("3.13.0")), ImageVerdict::Matches);
    }

    #[test]
    fn empty_and_no_value_labels_are_unlabeled() {
        assert_eq!(parse_version_label("\n"), None);
        assert_eq!(parse_version_label("<no value>\n"), None);
        assert_eq!(parse_version_label("3.13.0\n").as_deref(), Some("3.13.0"));
    }
}
