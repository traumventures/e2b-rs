//! The template builder ([`Template`]): the images sandboxes start from.
//!
//! Sends the requests of the official SDKs: `POST /v3/templates` asks for a build, `GET
//! /templates/{id}/files/{hash}` for the upload link of each `COPY`, `POST /v2/templates/{id}/builds/{build}`
//! starts it, and `GET /templates/{id}/builds/{build}/status` follows it.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::api::ApiClient;
use crate::config::ConnectionConfig;
use crate::error::{Error, Result};

mod dockerfile;
mod files;

/// How long one upload may take, as in the official SDKs.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(3600);
const POLL: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
enum StepKind {
    Copy,
    Run,
    Env,
    Workdir,
    User,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Step {
    kind: StepKind,
    args: Vec<String>,
    force: bool,
}

/// Options for [`Template::copy_with`].
#[derive(Clone, Debug, Default)]
pub struct CopyOptions {
    /// Owner of the files; root by default.
    pub user: Option<String>,
    /// File mode, e.g. `0o755`; that of the source by default.
    pub mode: Option<u32>,
}

/// A line of a build's log.
#[derive(Clone, Debug, Deserialize)]
pub struct BuildLogEntry {
    pub timestamp: DateTime<Utc>,
    pub level: String,
    pub message: String,
}

/// Callback receiving the log of a build.
pub type BuildLogCallback = Arc<dyn Fn(&BuildLogEntry) + Send + Sync>;

/// Options for [`Template::build`].
#[derive(Clone, Default)]
pub struct BuildOptions {
    /// `None` leaves the server default.
    pub cpu_count: Option<u32>,
    pub memory_mb: Option<u32>,
    pub min_free_disk_mb: Option<u32>,
    pub tags: Vec<String>,
    /// Build every layer again.
    pub skip_cache: bool,
    pub on_log: Option<BuildLogCallback>,
}

impl std::fmt::Debug for BuildOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuildOptions")
            .field("cpu_count", &self.cpu_count)
            .field("memory_mb", &self.memory_mb)
            .field("min_free_disk_mb", &self.min_free_disk_mb)
            .field("tags", &self.tags)
            .field("skip_cache", &self.skip_cache)
            .finish_non_exhaustive()
    }
}

/// A build that was started (`BuildInfo`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildInfo {
    pub name: String,
    pub template_id: String,
    pub build_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BuildState {
    Waiting,
    Building,
    Ready,
    Error,
}

#[derive(Clone, Debug, Deserialize)]
pub struct BuildFailure {
    pub message: String,
    #[serde(default)]
    pub step: Option<String>,
}

/// Where a build is (`Template.getBuildStatus`).
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildStatus {
    pub status: BuildState,
    #[serde(default)]
    pub log_entries: Vec<BuildLogEntry>,
    /// Why it failed.
    #[serde(default)]
    pub reason: Option<BuildFailure>,
}

#[derive(Deserialize)]
struct Requested {
    #[serde(rename = "templateID")]
    template_id: String,
    #[serde(rename = "buildID")]
    build_id: String,
}

#[derive(Deserialize)]
struct UploadLink {
    present: bool,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    headers: std::collections::HashMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Base {
    Image(String),
    Template(String),
}

/// Describes a sandbox template (builder style) and builds it.
///
/// ```no_run
/// # async fn demo() -> e2b::Result<()> {
/// use e2b::{BuildOptions, ConnectionConfig, Template};
/// let template = Template::from_image("debian:stable-slim")
///     .apt_install(["git", "ca-certificates"])
///     .copy("server", "/usr/local/bin/server")?;
/// template.build("my-server", BuildOptions::default(), &ConnectionConfig::from_env()).await?;
/// # Ok(()) }
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Template {
    base: Base,
    steps: Vec<Step>,
    context: PathBuf,
    start_cmd: Option<String>,
    ready_cmd: Option<String>,
}

impl Template {
    fn new(base: Base) -> Self {
        Template {
            base,
            steps: Vec::new(),
            context: PathBuf::from("."),
            start_cmd: None,
            ready_cmd: None,
        }
    }

    /// Starts from a container image. It must have `/etc/os-release`.
    pub fn from_image(image: impl Into<String>) -> Self {
        Self::new(Base::Image(image.into()))
    }

    /// Starts from another template.
    pub fn from_template(template: impl Into<String>) -> Self {
        Self::new(Base::Template(template.into()))
    }

    /// Reads the text of a Dockerfile, as `fromDockerfile` does: one stage; `CMD` and `ENTRYPOINT` become the start
    /// command; without `USER` and `WORKDIR` the template ends as `user` in `/home/user`. What would be ignored or
    /// built differently (several stages, here-documents, flags other than `--chown` and `--chmod`) is an error.
    pub fn from_dockerfile(text: &str) -> Result<Self> {
        dockerfile::parse(text)
    }

    /// The directory the sources of [`copy`](Self::copy) are in; the current one by default.
    pub fn context(mut self, dir: impl Into<PathBuf>) -> Self {
        self.context = dir.into();
        self
    }

    fn step(mut self, kind: StepKind, args: Vec<String>) -> Self {
        self.steps.push(Step { kind, args, force: false });
        self
    }

    /// Copies a file, a directory or the matches of a glob from the context.
    pub fn copy(self, src: impl Into<String>, dest: impl Into<String>) -> Result<Self> {
        self.copy_with(src, dest, CopyOptions::default())
    }

    pub fn copy_with(self, src: impl Into<String>, dest: impl Into<String>, options: CopyOptions) -> Result<Self> {
        let src = src.into();
        let inside = Path::new(&src)
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
        if src.is_empty() || !inside {
            return Err(Error::InvalidArgument(format!(
                "`{src}`: the source of a copy is a path inside the context directory"
            )));
        }
        let mode = options.mode.map(|m| format!("{m:04o}")).unwrap_or_default();
        Ok(self.step(StepKind::Copy, vec![src, dest.into(), options.user.unwrap_or_default(), mode]))
    }

    /// Runs a shell command as the current user.
    pub fn run_cmd(self, cmd: impl Into<String>) -> Self {
        self.step(StepKind::Run, vec![cmd.into()])
    }

    pub fn run_cmd_as(self, cmd: impl Into<String>, user: impl Into<String>) -> Self {
        self.step(StepKind::Run, vec![cmd.into(), user.into()])
    }

    pub fn apt_install<S: AsRef<str>>(self, packages: impl IntoIterator<Item = S>) -> Self {
        let packages: Vec<String> = packages.into_iter().map(|p| p.as_ref().to_owned()).collect();
        self.run_cmd_as(
            format!(
                "apt-get update && DEBIAN_FRONTEND=noninteractive DEBCONF_NOWARNINGS=yes apt-get install -y {}",
                packages.join(" ")
            ),
            "root",
        )
    }

    /// Environment of the build steps; sandboxes do not get it.
    pub fn set_envs<K: Into<String>, V: Into<String>>(self, envs: impl IntoIterator<Item = (K, V)>) -> Self {
        let args: Vec<String> = envs.into_iter().flat_map(|(k, v)| [k.into(), v.into()]).collect();
        if args.is_empty() {
            return self;
        }
        self.step(StepKind::Env, args)
    }

    pub fn set_workdir(self, dir: impl Into<String>) -> Self {
        self.step(StepKind::Workdir, vec![dir.into()])
    }

    pub fn set_user(self, user: impl Into<String>) -> Self {
        self.step(StepKind::User, vec![user.into()])
    }

    /// Runs `start` once at the end of the build and takes the snapshot when `ready` exits with 0.
    pub fn set_start_cmd(mut self, start: impl Into<String>, ready: impl Into<String>) -> Self {
        self.start_cmd = Some(start.into());
        self.ready_cmd = Some(ready.into());
        self
    }

    pub fn set_ready_cmd(mut self, ready: impl Into<String>) -> Self {
        self.ready_cmd = Some(ready.into());
        self
    }

    /// Builds the template under `name` and waits until sandboxes can start from it.
    pub async fn build(&self, name: &str, options: BuildOptions, config: &ConnectionConfig) -> Result<BuildInfo> {
        let info = self.build_in_background(name, &options, config).await?;
        let mut offset = 0;
        loop {
            let status = Self::build_status(&info, offset, config).await?;
            offset += status.log_entries.len();
            if let Some(tell) = &options.on_log {
                status.log_entries.iter().for_each(|entry| tell(entry));
            }
            // The log comes in pages: the rest of a finished build is read before its end is told.
            let more = !status.log_entries.is_empty();
            match status.status {
                BuildState::Ready | BuildState::Error if more => continue,
                BuildState::Ready => return Ok(info),
                BuildState::Error => {
                    let reason = status.reason.map(|r| match r.step {
                        Some(step) => format!("step {step}: {}", r.message),
                        None => r.message,
                    });
                    return Err(Error::Build(reason.unwrap_or_else(|| "unknown error".into())));
                }
                BuildState::Waiting | BuildState::Building => tokio::time::sleep(POLL).await,
            }
        }
    }

    /// Uploads the files and starts the build ([`build_status`](Self::build_status) follows it).
    pub async fn build_in_background(&self, name: &str, options: &BuildOptions, config: &ConnectionConfig) -> Result<BuildInfo> {
        let api = ApiClient::new(config.clone());
        let mut hashes = Vec::with_capacity(self.steps.len());
        for step in &self.steps {
            hashes.push(match step.kind {
                StepKind::Copy => {
                    let (context, src, dest) = (self.context.clone(), step.args[0].clone(), step.args[1].clone());
                    Some(blocking(move || files::hash(&context, &src, &dest)).await?)
                }
                _ => None,
            });
        }

        let mut body = json!({ "name": name });
        let fields = body.as_object_mut().expect("an object");
        let sizes = [
            ("cpuCount", options.cpu_count),
            ("memoryMB", options.memory_mb),
            ("minFreeDiskMb", options.min_free_disk_mb),
        ];
        for (key, value) in sizes {
            if let Some(value) = value {
                fields.insert(key.into(), json!(value));
            }
        }
        if !options.tags.is_empty() {
            fields.insert("tags".into(), json!(options.tags));
        }
        let (_, build): (_, Requested) = api.json(Method::POST, "/v3/templates", &[], Some(&body)).await?;

        for (step, hash) in self.steps.iter().zip(&hashes) {
            let Some(hash) = hash else { continue };
            let path = format!("/templates/{}/files/{hash}", build.template_id);
            let (_, link): (_, UploadLink) = api.json(Method::GET, &path, &[], None).await?;
            if let (false, Some(url)) = (link.present, link.url) {
                self.upload(&api, &step.args[0], &url, link.headers).await?;
            }
        }

        let path = format!("/v2/templates/{}/builds/{}", build.template_id, build.build_id);
        let body = self.body(&hashes, options.skip_cache);
        api.send(Method::POST, &path, &[], Some(&body)).await?;
        Ok(BuildInfo {
            name: name.to_owned(),
            template_id: build.template_id,
            build_id: build.build_id,
        })
    }

    async fn upload(&self, api: &ApiClient, src: &str, url: &str, headers: std::collections::HashMap<String, String>) -> Result<()> {
        let (context, from) = (self.context.clone(), src.to_owned());
        let archive = blocking(move || files::archive(&context, &from)).await?;
        // Not through `ApiClient::send`: the link has its own signature, and the API key is not for its host.
        let mut request = api.http.put(url).timeout(UPLOAD_TIMEOUT).body(archive);
        for (name, value) in headers {
            if !name.eq_ignore_ascii_case("content-length") {
                request = request.header(name, value);
            }
        }
        let answer = request.send().await.map_err(|e| Error::from_reqwest(e, "template upload"))?;
        if answer.status().is_success() {
            Ok(())
        } else {
            Err(Error::FileUpload(format!("`{src}`: HTTP {}", answer.status().as_u16())))
        }
    }

    fn body(&self, hashes: &[Option<String>], force: bool) -> Value {
        let steps: Vec<Value> = self
            .steps
            .iter()
            .zip(hashes)
            .map(|(step, hash)| {
                let mut out = json!({ "type": step.kind, "args": step.args, "force": step.force });
                if let Some(hash) = hash {
                    out["filesHash"] = json!(hash);
                }
                out
            })
            .collect();
        let mut body = json!({ "steps": steps, "force": force });
        match &self.base {
            Base::Image(image) => body["fromImage"] = json!(image),
            Base::Template(template) => body["fromTemplate"] = json!(template),
        }
        if let Some(cmd) = &self.start_cmd {
            body["startCmd"] = json!(cmd);
        }
        if let Some(cmd) = &self.ready_cmd {
            body["readyCmd"] = json!(cmd);
        }
        body
    }

    /// The state of a build and its log from entry `logs_offset` on.
    pub async fn build_status(info: &BuildInfo, logs_offset: usize, config: &ConnectionConfig) -> Result<BuildStatus> {
        let path = format!("/templates/{}/builds/{}/status", info.template_id, info.build_id);
        let query = [("logsOffset", logs_offset.to_string())];
        Ok(ApiClient::new(config.clone()).json(Method::GET, &path, &query, None).await?.1)
    }

    /// Whether there is a template of this name.
    pub async fn exists(name: &str, config: &ConnectionConfig) -> Result<bool> {
        let api = ApiClient::new(config.clone());
        match api.send(Method::GET, &format!("/templates/aliases/{name}"), &[], None).await {
            Ok(_) => Ok(true),
            Err(Error::Api { status: 404, .. }) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Deletes a template by name or id. `false` when it did not exist.
    pub async fn delete(name: &str, config: &ConnectionConfig) -> Result<bool> {
        let api = ApiClient::new(config.clone());
        match api.send(Method::DELETE, &format!("/templates/{name}"), &[], None).await {
            Ok(_) => Ok(true),
            Err(Error::Api { status: 404, .. }) => Ok(false),
            Err(e) => Err(e),
        }
    }
}

/// Reads and packs files off the async threads.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| Error::Protocol(format!("reading the context failed: {e}")))?
}

#[cfg(test)]
mod tests;
