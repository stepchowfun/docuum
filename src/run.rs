use crate::{
    Settings, Threshold,
    format::CodeStr,
    state::{self, State},
};
use byte_unit::{Byte, UnitType};
use jiff::Timestamp;
use log::{debug, error, info, trace, warn};
use regex::RegexSet;
use serde::{Deserialize, Serialize};
use std::{
    cmp::max,
    collections::{HashMap, HashSet, hash_map::Entry},
    io::{self, BufRead, BufReader, Error, ErrorKind},
    process::{Command, Stdio, exit},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    vec,
};

#[cfg(target_os = "linux")]
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use sysinfo::{Disk, Disks};

// When querying Docker or Podman for the image IDs corresponding to a list of
// container IDs, this is the maximum number of container IDs to query at once.
const CONTAINER_IDS_CHUNK_SIZE: usize = 100;

// Expire cached container image IDs if the event stream misses a container removal. This exceeds
// common healthcheck intervals so several checks can reuse a lookup.
const IMAGE_ID_CACHE_TTL: Duration = Duration::from_mins(5);

// Last-used timestamps are only updated once they're at least this old, which bounds how often the
// state is persisted when an image is used repeatedly (e.g., by healthchecks)
// [tag:last_used_granularity].
const LAST_USED_GRANULARITY: Duration = Duration::from_mins(1);

type Destructor = Box<dyn FnOnce() + Send>;
type Destructors = Arc<Mutex<Vec<Destructor>>>;

// Select an explicit backend without probing. Otherwise inspect the `--version` output.
// With no override, try Docker before Podman. An unknown engine or failed detection exits.
pub fn new_engine(engine: Option<String>, cmd: Option<String>) -> Box<dyn Engine> {
    if let Some(value) = engine {
        match value.to_lowercase().as_str() {
            "docker" => Box::new(Docker::new(&cmd.unwrap_or(String::from("docker")))),
            "podman" => Box::new(Podman::new(&cmd.unwrap_or(String::from("podman")))),
            &_ => {
                println!("Uknown engine type '{value}'");
                exit(1);
            }
        }
    } else {
        let commands = match cmd {
            Some(command) => vec![command],
            None => vec![String::from("docker"), String::from("podman")],
        };

        for command in commands {
            let Ok(parts) = shell_words::split(&command) else {
                continue;
            };

            // Probe only the command prefix; its version output selects the backend
            let candidate = Docker { cmd: parts };
            let Ok(output) = candidate
                .engine_command(&["--version"])
                .and_then(|mut command| command.stderr(Stdio::inherit()).output())
            else {
                continue;
            };
            if !output.status.success() {
                continue;
            }

            let version = String::from_utf8_lossy(&output.stdout);
            for line in version.lines().map(str::trim_start) {
                if line.starts_with("Docker version ") {
                    return Box::new(candidate);
                }
                if line.starts_with("podman version ") {
                    return Box::new(Podman { cmd: candidate.cmd });
                }
            }
        }

        eprintln!(
            "Unable to identify a container engine. Specify --engine docker or --engine podman.",
        );
        exit(1);
    }
}

pub type EventStream<'a> = Box<dyn Iterator<Item = io::Result<Event>> + 'a>;

// Shared interface for the Docker and Podman backends
pub trait Engine {
    fn get_uninspectable_container_statuses(&self) -> &'static [&'static str];
    fn get_container_statuses(&self) -> &'static [&'static str];
    fn get_cmd(&self) -> &Vec<String>;
    #[cfg(target_os = "linux")]
    fn get_root(&self) -> String;
    fn parent_id(&self, state: &State, image_id: &str) -> io::Result<Option<String>>;
    fn delete_image(&self, image: &str, image_record: &ImageRecord) -> io::Result<()>;
    fn read_events(&self, destructors: &Destructors) -> io::Result<EventStream<'_>>;

    // Append the operation's arguments to the engine prefix and log at trace level
    // Return an error if the prefix has no executable
    // Leave process startup and stream handling to the caller
    fn engine_command(&self, args: &[&str]) -> io::Result<Command> {
        let (program, fixed_args) = self
            .get_cmd()
            .split_first()
            .filter(|(program, _)| !program.is_empty())
            .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "Missing engine executable."))?;

        let mut command = Command::new(program);
        command.args(fixed_args).args(args);
        trace!("Engine command: {command:?}");
        Ok(command)
    }

    // Log total image size when available, without making it a precondition for deletion.
    fn log_image_deletion(&self, image: &str) {
        if !log::log_enabled!(log::Level::Info) {
            return;
        }

        match self.image_size(image) {
            Ok(size) => info!(
                "Deleting image {} (total size: {})\u{2026}",
                image.code_str(),
                size.get_appropriate_unit(UnitType::Decimal),
            ),
            Err(error) => {
                debug!(
                    "Unable to determine size of image {}: {error}",
                    image.code_str(),
                );
                info!("Deleting image {}\u{2026}", image.code_str());
            }
        }
    }

    fn image_size(&self, image: &str) -> io::Result<Byte> {
        let output = self
            .engine_command(&["image", "inspect", "--format", "{{json .Size}}B", image])?
            .output()?;
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "Image inspection failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim(),
            )));
        }

        let size = String::from_utf8(output.stdout)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        Byte::parse_str(size.trim(), true)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }

    // Ask for the ID of an image.
    fn image_id(&self, image: &str) -> io::Result<String> {
        // Query for the image ID
        let output = self
            .engine_command(&["image", "inspect", "--format", "{{.ID}}", image])?
            .stderr(Stdio::inherit())
            .output()?;

        // Ensure the command succeeded.
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "Unable to determine ID of image {}.",
                image.code_str(),
            )));
        }

        let raw_id = String::from_utf8(output.stdout)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;

        self.normalize_image_id(&raw_id).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Invalid ID for image {image}: {raw_id:?}"),
            )
        })
    }

    // Normalize Podman's unprefixed image IDs to the `sha256:` form
    fn normalize_image_id(&self, id: &str) -> Option<String> {
        let id = id.trim();
        let hash = id.strip_prefix("sha256:").unwrap_or(id);
        if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        Some(format!("sha256:{}", hash.to_ascii_lowercase()))
    }

    // Query for all the images
    fn list_image_records(&self, state: &State) -> io::Result<HashMap<String, ImageRecord>> {
        // Get the IDs and creation timestamps of all the images.
        let output = self
            .engine_command(&[
                "image",
                "ls",
                "--all",
                "--no-trunc",
                "--format",
                "{{.ID}}\\t{{.Repository}}\\t{{.Tag}}\\t{{.CreatedAt}}",
            ])?
            .stderr(Stdio::inherit())
            .output()?;

        // Ensure the command succeeded.
        if !output.status.success() {
            return Err(io::Error::other("Unable to list images."));
        }

        // Interpret the output bytes as UTF-8 and parse the lines.
        let mut image_records = HashMap::<_, ImageRecord>::new();
        for line in String::from_utf8(output.stdout)
            .map_err(io::Error::other)?
            .lines()
        {
            let trimmed_line = line.trim();

            if trimmed_line.is_empty() {
                continue;
            }

            let image_parts = trimmed_line.split('\t').collect::<Vec<_>>();
            if let [id, repository, tag, date_str] = image_parts[..] {
                let repository_tag = RepositoryTag {
                    repository: repository.to_owned(),
                    tag: tag.to_owned(),
                };

                let normal_id = self
                    .normalize_image_id(id)
                    .ok_or_else(|| Error::new(ErrorKind::InvalidData, "Invalid image ID"))?;

                // Keep all tags for `--keep` matching and Podman removal.
                match image_records.entry(normal_id.clone()) {
                    Entry::Occupied(mut entry) => {
                        (entry.get_mut()).repository_tags.push(repository_tag);
                    }
                    Entry::Vacant(entry) => {
                        entry.insert(ImageRecord {
                            parent_id: self.parent_id(state, normal_id.as_str())?,
                            created_since_epoch: parse_docker_date(date_str)?,
                            repository_tags: vec![repository_tag],
                        });
                    }
                }
            } else {
                return Err(io::Error::other(
                    "Failed to parse image list output from Docker.",
                ));
            }
        }

        Ok(image_records)
    }

    fn image_ids_in_use(&self) -> io::Result<HashSet<String>> {
        // Query for the IDs of inspectable containers
        let status_filters = self
            .get_container_statuses()
            .iter()
            .filter(|status| !self.get_uninspectable_container_statuses().contains(status))
            .map(|status| format!("status={status}"))
            .collect::<Vec<_>>();
        let list_args = ["container", "ls", "--all"]
            .into_iter()
            .chain(
                status_filters
                    .iter()
                    .flat_map(|status| ["--filter", status.as_str()]),
            )
            .chain(["--no-trunc", "--format", "{{.ID}}"])
            .collect::<Vec<_>>();
        let container_ids_output = self
            .engine_command(&list_args)?
            .stderr(Stdio::inherit())
            .output()?;

        // Ensure the command succeeded.
        if !container_ids_output.status.success() {
            return Err(io::Error::other("Unable to list containers."));
        }

        // Interpret the output bytes as UTF-8 and parse the lines.
        let container_ids = String::from_utf8(container_ids_output.stdout)
            .map_err(io::Error::other)
            .map(|output| {
                output
                    .lines()
                    .filter_map(|line| {
                        let trimmed_line = line.trim();

                        if trimmed_line.is_empty() {
                            None
                        } else {
                            Some(trimmed_line.to_owned())
                        }
                    })
                    .collect::<Vec<_>>()
            })?;

        // Group the container IDs into chunks and query the engine for the image IDs
        let mut image_ids = HashSet::new();
        for chunk in container_ids.chunks(CONTAINER_IDS_CHUNK_SIZE) {
            // Query the engine for the image IDs for this chunk. !DOCME
            let inspect_args = ["container", "inspect", "--format", "{{.Image}}"]
                .into_iter()
                .chain(chunk.iter().map(String::as_str))
                .collect::<Vec<_>>();
            let image_ids_output = self
                .engine_command(&inspect_args)?
                .stderr(Stdio::inherit())
                .output()?;

            // Ensure the command succeeded.
            if !image_ids_output.status.success() {
                return Err(io::Error::other(
                    "Unable to determine IDs of images currently in use by containers.",
                ));
            }

            // Interpret the output bytes as UTF-8 and parse the lines.
            let output = String::from_utf8(image_ids_output.stdout).map_err(io::Error::other)?;
            for raw_id in output.lines().map(str::trim).filter(|id| !id.is_empty()) {
                let id = self.normalize_image_id(raw_id).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("Invalid container image ID {raw_id:?}"),
                    )
                })?;
                image_ids.insert(id);
            }
        }

        Ok(image_ids)
    }

    // Get the total space used by images
    #[expect(clippy::map_err_ignore)]
    fn space_usage(&self) -> io::Result<Byte> {
        let output = self
            .engine_command(&["system", "df", "--format", "{{json .}}"])?
            .stderr(Stdio::inherit())
            .output()?;

        // Ensure the command succeeded.
        if !output.status.success() {
            return Err(io::Error::other(
                "Unable to determine the disk space used by Docker images.",
            ));
        }

        // Find the relevant line of output.
        String::from_utf8(output.stdout)
            .map_err(io::Error::other)
            .and_then(|output| {
                for line in output.lines() {
                    // Parse the line as a space record.
                    if let Ok(space_record) = serde_json::from_str::<SpaceRecord>(line) {
                        // Return early if we found the record we're looking for.
                        if space_record.r#type == "Images" {
                            // Podman reports the exact byte count alongside the formatted size.
                            if let Some(raw_size) = space_record.raw_size
                                && let Ok(bytes) = u64::try_from(raw_size)
                            {
                                return Ok(Byte::from(bytes));
                            }

                            return Byte::parse_str(&space_record.size, true).map_err(|_| {
                                io::Error::other(format!(
                                    "Unable to parse {} from {}.",
                                    space_record.size.code_str(),
                                    "docker system df".code_str(),
                                ))
                            });
                        }
                    }
                }

                Err(io::Error::other(format!(
                    "Unable to parse output of {}: {}",
                    "docker system df".code_str(),
                    output.code_str(),
                )))
            })
    }

    fn container_image_id(
        &self,
        container_id: &str,
        event_image: Option<&str>,
    ) -> io::Result<String> {
        let output = self
            .engine_command(&[
                "container",
                "inspect",
                "--format",
                "{{.Image}}",
                container_id,
            ])?
            .output()?;

        if !output.status.success() {
            let error = format!(
                "Unable to inspect container {container_id} ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim(),
            );
            // Exit events can outlive an automatically removed container. Don't report the
            // container inspection failure if the event's image reference resolves instead.
            if let Some(image) = event_image.filter(|image| !image.is_empty()) {
                return self.image_id(image).map_err(|fallback_error| {
                    io::Error::other(format!(
                        "{error}; image lookup also failed: {fallback_error}",
                    ))
                });
            }
            return Err(io::Error::other(error));
        }

        let id = String::from_utf8(output.stdout)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;

        self.normalize_image_id(&id).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Invalid image ID for container {container_id}: {id:?}"),
            )
        })
    }
}

pub struct Docker {
    cmd: Vec<String>,
}

// Adapt Podman's storage accounting, image removal, and event format
pub struct Podman {
    cmd: Vec<String>,
}

impl Docker {
    pub fn new(cmd: &str) -> Docker {
        Docker {
            cmd: shell_words::split(cmd).unwrap_or(vec![String::from("docker")]),
        }
    }
}

impl Podman {
    // Accept wrapper arguments as part of the Podman command prefix
    pub fn new(cmd: &str) -> Podman {
        Podman {
            cmd: shell_words::split(cmd).unwrap_or(vec![String::from("podman")]),
        }
    }
}

impl Engine for Docker {
    fn get_uninspectable_container_statuses(&self) -> &'static [&'static str] {
        &["dead", "removing"]
    }
    fn get_container_statuses(&self) -> &'static [&'static str] {
        &[
            "created",
            "dead",
            "exited",
            "paused",
            "removing",
            "restarting",
            "running",
        ]
    }

    fn get_cmd(&self) -> &Vec<String> {
        &self.cmd
    }

    #[cfg(target_os = "linux")]
    fn get_root(&self) -> String {
        String::from("{{.DockerRootDir}}")
    }
    // Get the ID of the parent of an image (if the parent exists), querying Docker if necessary.
    fn parent_id(&self, state: &State, image_id: &str) -> io::Result<Option<String>> {
        // If we already know the parent, just return it.
        if let Some(image) = state.images.get(image_id) {
            return Ok(image.parent_id.clone());
        }

        let output = self
            .engine_command(&["image", "inspect", "--format", "{{.Parent}}", image_id])?
            .output()?;

        // Ensure the command succeeded.
        if !output.status.success() {
            // [tag:missing_parent_behavior] When the image doesn't have a
            // `Parent`, Docker Engine API v1.52 (which ships with Docker Engine
            // v29.0) and higher omit it. Previous versions return empty string.
            if let Ok(output_err) = String::from_utf8(output.stderr) {
                if output_err.contains("map has no entry for key \"Parent\"") {
                    return Ok(None);
                }

                return Err(io::Error::other(format!(
                    "{}Unable to determine ID of the parent of image {}.",
                    output_err,
                    image_id.code_str(),
                )));
            }

            return Err(io::Error::other(format!(
                "Unable to determine ID of the parent of image {}.",
                image_id.code_str(),
            )));
        }

        // Interpret the output bytes as UTF-8 and trim any leading/trailing whitespace.
        String::from_utf8(output.stdout)
            .map(|output| {
                let trimmed_output = output.trim();

                // [ref:missing_parent_behavior] Does the image even have a parent?
                if trimmed_output.is_empty() {
                    None
                } else {
                    Some(trimmed_output.to_owned())
                }
            })
            .map_err(io::Error::other)
    }

    // Delete a Docker image.
    fn delete_image(&self, image: &str, _: &ImageRecord) -> io::Result<()> {
        self.log_image_deletion(image);

        let child = self
            .engine_command(&["image", "rm", "--force", "--no-prune", image])?
            .stderr(Stdio::inherit())
            .stdout(Stdio::piped())
            .spawn()?;

        // Ensure the command succeeded.
        if !child.wait_with_output()?.status.success() {
            return Err(io::Error::other(format!(
                "Unable to delete image {}.",
                image.code_str(),
            )));
        }

        Ok(())
    }

    fn read_events(
        &self,
        destructors: &Arc<Mutex<Vec<Box<dyn FnOnce() + Send>>>>,
    ) -> io::Result<EventStream<'_>> {
        // Spawn `docker system events --format '{{json .}}'`.
        let mut child = self
            .engine_command(&["system", "events", "--format", "{{json .}}"])?
            .stderr(Stdio::inherit())
            .stdout(Stdio::piped()) // [tag:docker_events_stdout]
            .spawn()?;

        // Read JSON lines from the listener's piped stdout [ref:docker_events_stdout].
        let reader = BufReader::new(
            child
                .stdout
                .take()
                .expect("Failed to read docker event listener's stdout"),
        );

        // Stop the child process when this run ends or a termination signal arrives.
        destructors.lock().unwrap().push(Box::new(move || {
            if let Err(error) = child.kill() {
                error!("{error}");
            } else if let Err(error) = child.wait() {
                error!("{error}");
            }
        }));

        // The integration test waits for this log [tag:listening_for_docker_events]
        info!("Listening for Docker events\u{2026}");

        let mut container_images = ImageIdCache::new();
        Ok(Box::new(reader.lines().filter_map(move |line_result| {
            let line = match line_result {
                Ok(line) => line,
                Err(error) => return Some(Err(error)),
            };

            // The integration test uses these logs to synchronize [tag:incoming_event]
            trace!("Incoming event: {}", line.code_str());

            match serde_json::from_str::<DockerEvent>(&line) {
                Ok(event) => {
                    if event.r#type != "container" && event.r#type != "image" {
                        trace!("Dropped due to irrelevance.");
                        return None;
                    }
                    let image_id = if event.r#type == "container" {
                        let result =
                            container_images.get(&event.actor.id, Instant::now(), |container_id| {
                                self.container_image_id(container_id, None)
                            });
                        if event.action == "destroy" {
                            container_images.remove(&event.actor.id);
                        }

                        match result.or_else(|error| {
                            let image = event
                                .actor
                                .attributes
                                .image
                                .as_deref()
                                .filter(|image| !image.is_empty())
                                .ok_or(error)?;
                            self.image_id(image)
                        }) {
                            Ok(id) => id,
                            Err(error) => {
                                debug!("Skipping event for container {}. {error}", event.actor.id);
                                return None;
                            }
                        }
                    } else if matches!(event.action.as_str(), "untag" | "delete") {
                        if event.action == "delete" {
                            container_images.clear();
                        }
                        event.actor.id.clone()
                    } else {
                        let image_name = event.actor.id.as_str();
                        match self.image_id(image_name) {
                            Ok(id) => id,
                            Err(error) => {
                                debug!(
                                    "Rescanning after Docker {} event for {image_name}. {error}",
                                    event.action,
                                );
                                container_images.clear();
                                return Some(Ok(Event::RescanImages));
                            }
                        }
                    };

                    trace!("Parsed as: {}", format!("{event:?}").code_str());

                    Some(Ok(Event::Image(ImageEvent {
                        r#type: event.r#type,
                        action: event.action,
                        id: image_id,
                    })))
                }
                Err(error) => {
                    trace!("Skipping due to: {error}");
                    None
                }
            }
        })))
    }
}

impl Engine for Podman {
    fn get_uninspectable_container_statuses(&self) -> &'static [&'static str] {
        &["removing"]
    }
    fn get_container_statuses(&self) -> &'static [&'static str] {
        &[
            "created",
            "initialized",
            "exited",
            "paused",
            "removing",
            "running",
        ]
    }
    fn get_cmd(&self) -> &Vec<String> {
        &self.cmd
    }

    #[cfg(target_os = "linux")]
    fn get_root(&self) -> String {
        String::from("{{.Store.GraphRoot}}")
    }
    // Treat Podman images as independent nodes rather than querying parent metadata
    fn parent_id(&self, _state: &State, _image_id: &str) -> io::Result<Option<String>> {
        Ok(None)
    }

    // Untag all but the first listed name before attempting removal without `--force`
    // If an untag or the removal fails, attempt to restore the tags we untagged
    fn delete_image(&self, image: &str, image_record: &ImageRecord) -> io::Result<()> {
        self.log_image_deletion(image);

        let mut removed_tags = Vec::new();
        let removal = (|| {
            for repo in image_record.repository_tags.iter().skip(1) {
                let tag = format!("{}:{}", repo.repository, repo.tag);
                trace!("untagging {tag} from image {image}");

                let output = self
                    .engine_command(&["untag", image, tag.as_str()])?
                    .stderr(Stdio::inherit())
                    .output()?;
                if !output.status.success() {
                    return Err(io::Error::other(format!(
                        "Unable to untag {tag} from image {image} ({}).",
                        output.status,
                    )));
                }
                removed_tags.push(tag);
            }

            let child = self
                .engine_command(&["image", "rm", "--no-prune", image])?
                .stderr(Stdio::inherit())
                .stdout(Stdio::piped())
                .spawn()?;

            if !child.wait_with_output()?.status.success() {
                return Err(io::Error::other(format!(
                    "Unable to delete image {}.",
                    image.code_str(),
                )));
            }

            Ok(())
        })();

        if let Err(error) = removal {
            self.restore_image_tags(image, &removed_tags);
            return Err(error);
        }

        Ok(())
    }

    fn read_events(
        &self,
        destructors: &Arc<Mutex<Vec<Box<dyn FnOnce() + Send>>>>,
    ) -> io::Result<EventStream<'_>> {
        let mut child = self
            .engine_command(&["system", "events", "--format", "{{json .}}"])?
            .stderr(Stdio::inherit())
            .stdout(Stdio::piped()) // [tag:podman_events_stdout]
            .spawn()?;

        // Read JSON lines from the listener's piped stdout [ref:podman_events_stdout].
        let reader = BufReader::new(
            child
                .stdout
                .take()
                .expect("Failed to read podman event listener"),
        );

        // Stop the child process when this run ends or a termination signal arrives.
        destructors.lock().unwrap().push(Box::new(move || {
            if let Err(error) = child.kill() {
                error!("{error}");
            } else if let Err(error) = child.wait() {
                error!("{error}");
            }
        }));

        info!("Listening for Podman events\u{2026}");

        Ok(Box::new(self.parse_events(reader)))
    }
}

impl Podman {
    // Distinguish an absent image or tag (exit code 1) from a failed existence check
    fn image_exists(&self, image: &str) -> io::Result<bool> {
        let output = self
            .engine_command(&["image", "exists", image])?
            .stderr(Stdio::inherit())
            .output()?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(io::Error::other(format!(
                "Podman image existence check failed ({}).",
                output.status,
            ))),
        }
    }

    // Attempt restoration only if the image still exists and the tag is still free
    fn restore_image_tags(&self, image: &str, removed_tags: &[String]) {
        if removed_tags.is_empty() {
            return;
        }

        match self.image_exists(image) {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                warn!("Unable to check image {image} before restoring its tags. {error}");
                return;
            }
        }

        for tag in removed_tags {
            match self.image_exists(tag) {
                Ok(false) => {}
                Ok(true) => {
                    debug!("Leaving tag {tag} with its current image.");
                    continue;
                }
                Err(error) => {
                    warn!("Unable to check whether tag {tag} is available. {error}");
                    continue;
                }
            }

            match self
                .engine_command(&["tag", image, tag.as_str()])
                .and_then(|mut command| command.stderr(Stdio::inherit()).output())
            {
                Ok(output) if output.status.success() => {
                    debug!("Restored tag {tag} on image {image}.");
                }
                Ok(output) => warn!(
                    "Unable to restore tag {tag} on image {image} ({}).",
                    output.status,
                ),
                Err(error) => warn!("Unable to restore tag {tag} on image {image}. {error}"),
            }
        }
    }

    // Emit a deletion only after confirming the image is absent from the store
    fn removed_image_event(&self, id: &str) -> Option<Event> {
        let id = self.normalize_image_id(id)?;

        // Podman can also send a remove event after untagging or a failed removal.
        match self.image_exists(&id) {
            Ok(false) => Some(Event::Image(ImageEvent {
                r#type: String::from("image"),
                action: String::from("delete"),
                id,
            })),
            Ok(true) => None,
            Err(error) => {
                warn!("Unable to check whether image {id} was removed. {error}");
                None
            }
        }
    }

    fn container_event(&self, event: PodmanContainerEvent) -> Option<Event> {
        if event.r#type != "container" {
            return None;
        }
        trace!("Parsed as: {}", format!("{event:?}").code_str());

        // The Image field can be a name rather than an ID. Prefer the container's actual
        // image ID to resolving a name that may now point to a different image.
        let image = event.image.as_deref();
        let id = if let Some(id) = image.and_then(|image| self.normalize_image_id(image)) {
            id
        } else {
            match self.container_image_id(&event.id, image) {
                Ok(id) => id,
                Err(error) => {
                    debug!("Skipping event for container {}. {error}", event.id);
                    return None;
                }
            }
        };
        let action = if event.status == "died" {
            String::from("die")
        } else {
            event.status
        };
        Some(Event::Image(ImageEvent {
            r#type: event.r#type,
            action,
            id,
        }))
    }

    // Translate supported Podman events into the shared event format
    // Skip malformed or unrelated records, but forward read errors so the caller retries
    fn parse_events<'a>(
        &'a self,
        reader: impl BufRead + 'a,
    ) -> impl Iterator<Item = io::Result<Event>> + 'a {
        reader.lines().filter_map(move |line_result| {
            let line = match line_result {
                Ok(line) => line,
                Err(error) => return Some(Err(error)),
            };

            trace!("Incoming event: {}", line.code_str());

            let event = match serde_json::from_str::<PodmanStatus>(&line) {
                Ok(status) => match status.status.as_str() {
                    // A commit reports the source container. Rescan to find the new image.
                    "commit" if status.r#type == "container" => Some(Event::RescanImages),
                    "remove" if status.r#type == "image" => {
                        self.removed_image_event(status.id.as_deref()?)
                    }
                    "tag" | "pull" | "untag" | "push" | "loadfromarchive" => {
                        match serde_json::from_str::<PodmanImageEvent>(&line) {
                            Ok(event) => {
                                let Some(image_id) = self.normalize_image_id(&event.id) else {
                                    let (status, id) = (&event.status, &event.id);
                                    debug!("Invalid Podman {status} image ID {id:?}");
                                    return None;
                                };

                                trace!("Parsed as: {}", format!("{event:?}").code_str());
                                Some(Event::Image(ImageEvent {
                                    r#type: event.r#type,
                                    action: event.status,
                                    id: image_id,
                                }))
                            }
                            Err(error) => {
                                trace!("Skipping due to: {error}");
                                None
                            }
                        }
                    }
                    "start" | "died" => match serde_json::from_str::<PodmanContainerEvent>(&line) {
                        Ok(event) => self.container_event(event),
                        Err(error) => {
                            trace!("Skipping due to: {error}");
                            None
                        }
                    },
                    "build" => match serde_json::from_str::<PodmanCreateEvent>(&line) {
                        Ok(event) => {
                            // Build records put the image ID in `Name`
                            let Some(image_id) = self.normalize_image_id(&event.name) else {
                                debug!(
                                    "Skipping Podman build event with invalid image ID {:?}",
                                    event.name,
                                );
                                return None;
                            };

                            trace!("Parsed as: {}", format!("{event:?}").code_str());
                            Some(Event::Image(ImageEvent {
                                r#type: event.r#type,
                                action: String::from("create"),
                                id: image_id,
                            }))
                        }
                        Err(error) => {
                            trace!("Skipping due to: {error}");
                            None
                        }
                    },
                    other => {
                        warn!("Skipping event with type {other}");
                        None
                    }
                },
                Err(error) => {
                    trace!("Skipping due to: {error}");
                    None
                }
            };
            event.map(Ok)
        })
    }
}

// A Docker event (a line of output from `docker system events --format '{{json .}}'`)
#[derive(Deserialize, Serialize, Debug)]
pub struct DockerEvent {
    #[serde(rename = "Type")]
    r#type: String,

    #[serde(rename = "Action")]
    action: String,

    #[serde(rename = "Actor")]
    actor: DockerEventActor,
}

// A Docker event actor
#[derive(Deserialize, Serialize, Debug)]
struct DockerEventActor {
    #[serde(rename = "ID")]
    id: String,

    #[serde(rename = "Attributes")]
    attributes: DockerEventActorAttributes,
}

// Docker event actor attributes
#[derive(Deserialize, Serialize, Debug)]
struct DockerEventActorAttributes {
    image: Option<String>,
}

// Podman image events carry the image ID and action in top-level fields
#[derive(Deserialize, Serialize, Debug)]
pub struct PodmanImageEvent {
    #[serde(rename = "Type")]
    r#type: String,

    #[serde(rename = "Status")]
    status: String,

    #[serde(rename = "ID")]
    id: String,
}

// Podman lifecycle events carry the container ID and may also name its image
#[derive(Deserialize, Serialize, Debug)]
pub struct PodmanContainerEvent {
    #[serde(rename = "Type")]
    r#type: String,

    #[serde(rename = "Status")]
    status: String,

    #[serde(rename = "ID")]
    id: String,

    #[serde(rename = "Image")]
    image: Option<String>,
}

// Read the common Podman fields before decoding the action-specific payload
#[derive(Deserialize, Serialize, Debug)]
struct PodmanStatus {
    #[serde(rename = "Type")]
    r#type: String,
    #[serde(rename = "Status")]
    status: String,
    #[serde(rename = "ID")]
    id: Option<String>,
}

// Podman build events put the resulting image ID in `Name`
#[derive(Deserialize, Serialize, Debug)]
pub struct PodmanCreateEvent {
    #[serde(rename = "Type")]
    r#type: String,

    #[serde(rename = "Name")]
    name: String,
}

#[derive(Debug)]
pub enum Event {
    Image(ImageEvent),
    RescanImages,
}

#[derive(Debug)]
pub struct ImageEvent {
    r#type: String,

    action: String,

    id: String,
}

// A line of output from `system df --format '{{json .}}'` on Docker or Podman
#[derive(Deserialize, Serialize, Debug)]
struct SpaceRecord {
    #[serde(rename = "Type")]
    r#type: String,

    #[serde(rename = "Size")]
    size: String,

    #[serde(rename = "RawSize")]
    raw_size: Option<i64>,
}

// Each image may be associated with multiple of these repository-tag pairs. Docker will always
// report at least one repository-tag pair for each image. For untagged images, `tag` will be
// `<none>`, and `repository` may also take on that value [tag:at_least_one_repository_tag].
#[derive(Clone, Debug, Eq, PartialEq)]
struct RepositoryTag {
    repository: String,
    tag: String,
}

// This is the information the engine reports when listing images. Note that the image
// ID is not included here because this struct will be used as the value type for a `HashMap` for
// which the key type is the image ID.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImageRecord {
    parent_id: Option<String>,
    created_since_epoch: Duration,
    repository_tags: Vec<RepositoryTag>, // [ref:at_least_one_repository_tag]
}

// This is a node in the image polyforest. Note that the image ID is not included here because this
// struct will be used as the value type for a `HashMap` for which the key type is the image ID.
#[derive(Clone, Debug, Eq, PartialEq)]
struct ImageNode {
    image_record: ImageRecord,
    last_used_since_epoch: Duration,
    ancestors: usize, // 0 for images with no parent or missing parent
}

// A cache of exact image IDs for Docker containers
struct ImageIdCache {
    // Map from container ID to image ID and the time at which it was resolved
    entries: HashMap<String, (String, Instant)>,
}

impl ImageIdCache {
    // Construct an empty cache.
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    // Return the ID of an image, using `resolve` to compute it if it isn't cached or is stale.
    fn get(
        &mut self,
        container_id: &str,
        now: Instant,
        resolve: impl FnOnce(&str) -> io::Result<String>,
    ) -> io::Result<String> {
        // Use the cached ID if it's fresh enough.
        if let Some((image_id, resolved_at)) = self.entries.get(container_id)
            && now.duration_since(*resolved_at) < IMAGE_ID_CACHE_TTL
        {
            trace!(
                "Using cached ID {} for container {}.",
                image_id.code_str(),
                container_id.code_str(),
            );
            return Ok(image_id.clone());
        }

        // Evict stale entries so the cache doesn't grow without bound.
        self.entries
            .retain(|_, (_, resolved_at)| now.duration_since(*resolved_at) < IMAGE_ID_CACHE_TTL);

        // Resolve the ID and remember it.
        let image_id = resolve(container_id)?;
        self.entries
            .insert(container_id.to_owned(), (image_id.clone(), now));
        Ok(image_id)
    }

    fn remove(&mut self, container_id: &str) {
        self.entries.remove(container_id);
    }

    // Forget all cached IDs.
    fn clear(&mut self) {
        self.entries.clear();
    }
}
// Read `DockerRootDir` or Podman's `Store.GraphRoot` from the selected backend
#[cfg(target_os = "linux")]
fn docker_root_dir(engine: &dyn Engine) -> io::Result<PathBuf> {
    let output = engine
        .engine_command(&["system", "info", "--format", &engine.get_root()])?
        .stderr(Stdio::inherit())
        .output()?;

    // Ensure the command succeeded.
    if !output.status.success() {
        return Err(io::Error::other(
            "Unable to determine the Docker root directory.",
        ));
    }

    // Trim the output.
    String::from_utf8(output.stdout)
        .map(|s| PathBuf::from(s.trim()))
        .map_err(io::Error::other)
}

// Find the disk containing a path.
#[cfg(target_os = "linux")]
fn get_disk_by_file<'a>(disks: &'a [Disk], path: &Path) -> io::Result<&'a Disk> {
    disks
        .iter()
        .filter(|d| path.starts_with(d.mount_point()))
        .max_by_key(|d| d.mount_point().as_os_str().len())
        .ok_or_else(|| {
            io::Error::other(format!("Unable to find disk for path {}.", path.code_str()))
        })
}

// Find size of filesystem on which the engine's storage root is located
#[cfg(target_os = "linux")]
fn docker_root_dir_filesystem_size(engine: &dyn Engine) -> io::Result<Byte> {
    let root_dir = docker_root_dir(engine)?;
    let disks = Disks::new_with_refreshed_list().map_err(io::Error::other)?;
    let disk = get_disk_by_file(&disks, &root_dir)?;
    Ok(Byte::from(disk.total_space()))
}

// The effect of updating the timestamp for an image
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Touch {
    // A new entry was created for the image.
    New,

    // The timestamp of an existing entry was updated.
    Updated,

    // The existing timestamp was recent enough to leave as is.
    Unchanged,
}

// Update the timestamp for an image, unless the existing one is recent
// [ref:last_used_granularity].
fn touch_image(
    state: &mut State,
    image_id: &str,
    verbose: bool,
    engine: &dyn Engine,
) -> io::Result<Touch> {
    let image_id = engine
        .normalize_image_id(image_id)
        .unwrap_or_else(|| panic!("could not normalize id {image_id}"));
    // Get the current timestamp.
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| {
            io::Error::other(format!(
                "Unable to compute the current timestamp: {error:?}.",
            ))
        })?;

    // Leave recent timestamps alone so the state doesn't need to be persisted for every event. A
    // timestamp in the future (e.g., due to the clock moving backward) is always replaced.
    if let Some(image) = state.images.get(&image_id)
        && now
            .checked_sub(image.last_used_since_epoch)
            .is_some_and(|elapsed| elapsed < LAST_USED_GRANULARITY)
    {
        trace!(
            "Skipping update of recent last-used timestamp for image {}.",
            image_id.code_str(),
        );
        return Ok(Touch::Unchanged);
    }

    // Log what we're about to do.
    if verbose {
        debug!(
            "Updating last-used timestamp for image {}\u{2026}",
            image_id.code_str(),
        );
    } else {
        trace!(
            "Updating last-used timestamp for image {}\u{2026}",
            image_id.code_str(),
        );
    }

    // Store the image metadata in the state.
    let previous = state.images.insert(
        image_id.clone(),
        state::Image {
            parent_id: engine.parent_id(state, image_id.as_str())?,
            last_used_since_epoch: now,
        },
    );
    Ok(if previous.is_none() {
        Touch::New
    } else {
        Touch::Updated
    })
}

// Parse the non-standard timestamp format Docker uses for `docker image ls`.
// Example input: "2017-12-20 16:30:49 -0500 EST".
fn parse_docker_date(timestamp: &str) -> io::Result<Duration> {
    // Time zone abbreviations like "EST" are ambiguous, so remove it before parsing.
    let timestamp_without_timezone_triad = timestamp
        .trim()
        .rsplitn(2, ' ')
        .last()
        .ok_or_else(|| io::Error::other("Failed to remove timezone string."))?;

    // Parse the date and convert it into a duration since the UNIX epoch.
    let duration = Timestamp::strptime("%Y-%m-%d %H:%M:%S %z", timestamp_without_timezone_triad)
        .map_err(io::Error::other)?
        .as_duration();

    // Convert the duration into a `std::time::Duration`. If the duration is negative, it will be
    // clamped to zero. This can occur when building images with `kaniko --reproducible`, as the
    // resulting images have `0001-01-01 00:00:00 +0000 UTC` for their creation timestamp.
    Ok(Duration::try_from(duration).unwrap_or(Duration::ZERO))
}

// Construct a polyforest of image nodes that reflects their parent-child relationships.
fn construct_polyforest(
    state: &State,
    first_run: bool,
    image_records: &HashMap<String, ImageRecord>,
    image_ids_in_use: &HashSet<String>,
) -> io::Result<HashMap<String, ImageNode>> {
    // Compute the current timestamp.
    let time_since_epoch = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => Ok(duration),
        Err(error) => Err(io::Error::other(format!(
            "Unable to compute the current timestamp: {error:?}.",
        ))),
    }?;

    // Construct the graph. It's a map, just like `image_records`, except the values are
    // `ImageNode`s rather than `ImageRecord`s. The majority of this code exists just to compute
    // the number of ancestors for each node.
    let mut polyforest = HashMap::new();
    for (image_id, image_record) in image_records {
        // Find the ancestors of the current image, including the current image itself.
        let mut image_ids_and_records_to_add = vec![];
        let mut image_id_and_record = (image_id.clone(), image_record.clone());
        loop {
            // Is the image already in the polyforest?
            if polyforest.contains_key(&image_id_and_record.0) {
                // The image has already been added.
                break;
            }

            // Schedule the image for addition in the polyforest.
            image_ids_and_records_to_add.push(image_id_and_record.clone());

            // Does the image have a parent?
            if let Some(parent_id) = &image_id_and_record.1.parent_id {
                // The image has a parent, but does it actually exist?
                if let Some(parent_image_record) = image_records.get(parent_id) {
                    // It does. Advance to the parent and continue.
                    image_id_and_record = (parent_id.clone(), parent_image_record.clone());
                    continue;
                }
            }

            // If we made it this far, the image is a root.
            break;
        }

        // Add the ancestor images gathered above to the polyforest. We add them in order of
        // ancestor before descendant because we need to ensure the number of ancestors of the
        // parent has already been computed when computing that of the child.
        while let Some(image_id_and_record_to_add) = image_ids_and_records_to_add.pop() {
            // Compute the last used date.
            let mut last_used_since_epoch = state.images.get(&image_id_and_record_to_add.0).map_or(
                if first_run {
                    image_id_and_record_to_add.1.created_since_epoch
                } else {
                    time_since_epoch
                },
                |image| image.last_used_since_epoch,
            );

            // If the image is in use by a container, update its timestamp.
            if image_ids_in_use.contains(&image_id_and_record_to_add.0) {
                last_used_since_epoch = max(last_used_since_epoch, time_since_epoch);
            }

            // Compute the number of ancestors.
            let ancestors =
                image_id_and_record_to_add
                    .1
                    .parent_id
                    .as_ref()
                    .map_or(0, |parent_id| {
                        polyforest
                            .get(parent_id)
                            .map_or(0, |parent_image_node: &ImageNode| {
                                parent_image_node.ancestors + 1
                            })
                    });

            // Add the image.
            polyforest.insert(
                image_id_and_record_to_add.0.clone(),
                ImageNode {
                    image_record: image_id_and_record_to_add.1.clone(),
                    last_used_since_epoch,
                    ancestors,
                },
            );
        }
    }

    // We need to ensure that each node's last used timestamp is at least as recent as those of all
    // the transitive descendants. We'll do this via a breadth first traversal, starting with the
    // leaves. Since we're working with a polyforest, we don't need to keep track of a "visited" set
    // like we usually would for BFS.
    let mut frontier = polyforest.keys().cloned().collect::<HashSet<_>>();
    for image_node in polyforest.values() {
        if let Some(parent_id) = &image_node.image_record.parent_id {
            frontier.remove(parent_id);
        }
    }

    // In each iteration of the outer loop, we traverse the frontier and build up a new frontier
    // for the subsequent iteration.
    while !frontier.is_empty() {
        let mut new_frontier = HashSet::new();

        for image_id in frontier {
            if let Some(image_node) = polyforest.get(&image_id).cloned()
                && let Some(parent_id) = &image_node.image_record.parent_id
                && let Some(parent_node) = polyforest.get_mut(parent_id)
            {
                parent_node.last_used_since_epoch = max(
                    parent_node.last_used_since_epoch,
                    image_node.last_used_since_epoch,
                );
                new_frontier.insert(parent_id.clone());
            }
        }

        frontier = new_frontier;
    }

    // If we made it this far, we have a polyforest!
    Ok(polyforest)
}

// The main vacuum logic
#[expect(clippy::too_many_lines)]
fn vacuum(
    state: &mut State,
    first_run: bool,
    threshold: Byte,
    keep: Option<&RegexSet>,
    deletion_chunk_size: usize,
    min_age: Option<Duration>,
    engine: &dyn Engine,
) -> io::Result<()> {
    // Find all images.
    let image_records = engine.list_image_records(state)?;

    // Find all images in use by containers.
    let image_ids_in_use = engine.image_ids_in_use()?;

    // Construct a polyforest of image nodes that reflects their parent-child relationships.
    let polyforest = construct_polyforest(state, first_run, &image_records, &image_ids_in_use)?;

    // Sort the images from least recently used to most recently used.
    // Break ties using the number of dependency layers.
    let mut sorted_image_nodes = polyforest.iter().collect::<Vec<_>>();
    sorted_image_nodes.sort_by(|x, y| {
        x.1.last_used_since_epoch
            .cmp(&y.1.last_used_since_epoch)
            .then(y.1.ancestors.cmp(&x.1.ancestors))
    });

    // Filter out images currently in use by containers. Attempting to delete these with `--force`
    // would only untag them without freeing any space.
    sorted_image_nodes.retain(|(image_id, _)| {
        if image_ids_in_use.contains(*image_id) {
            debug!(
                "Skipping image {} because it is in use by a container.",
                image_id.code_str(),
            );
            return false;
        }

        true
    });

    // If the user provided the `--keep` argument, we need to filter out images which match the
    // provided regexes.
    if let Some(regex_set) = keep {
        sorted_image_nodes.retain(|(_, image_node)| {
            for repository_tag in &image_node.image_record.repository_tags {
                // This string is used both for matching and for explaining why an image was kept.
                let repository_tag_string =
                    format!("{}:{}", repository_tag.repository, repository_tag.tag);
                if regex_set.is_match(&repository_tag_string) {
                    debug!(
                        "Ignored image {} due to the {} flag.",
                        repository_tag_string.code_str(),
                        "--keep".code_str(),
                    );
                    return false;
                }
            }

            true
        });
    }

    // If the `--min-age` argument is provided, we need to filter out images
    // which are newer than the provided duration.
    if let Some(duration) = min_age {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?;
        sorted_image_nodes.retain(|(image_id, image_node)| {
            let old_enough = now
                .checked_sub(image_node.last_used_since_epoch)
                .is_some_and(|age| age >= duration);
            if !old_enough {
                debug!(
                    "Ignored image {} due to the {} flag.",
                    image_id.code_str(),
                    "--min-age".code_str(),
                );
            }
            old_enough
        });
    }

    // Check if we're over the threshold.
    let mut deleted_image_ids = HashSet::new();
    let space = engine.space_usage()?;
    if space > threshold {
        info!(
            "Images are currently using {}, but the limit is {}.",
            space
                .get_appropriate_unit(UnitType::Decimal)
                .to_string()
                .code_str(),
            threshold
                .get_appropriate_unit(UnitType::Decimal)
                .to_string()
                .code_str(),
        );

        // Start deleting images, beginning with the least recently used.
        for image_ids in sorted_image_nodes.chunks_mut(deletion_chunk_size) {
            for (image_id, image_node) in image_ids {
                // Delete the image.
                if let Err(error) = engine.delete_image(image_id, &image_node.image_record) {
                    // The deletion failed. Just log the error and proceed.
                    error!("{error}");
                } else {
                    // Forget about the deleted image.
                    deleted_image_ids.insert(image_id.clone());
                }
            }

            // Break if we're within the threshold.
            let new_space = engine.space_usage()?;
            if new_space <= threshold {
                info!(
                    "Docker images are now using {}, which is within the limit of {}.",
                    new_space
                        .get_appropriate_unit(UnitType::Decimal)
                        .to_string()
                        .code_str(),
                    threshold
                        .get_appropriate_unit(UnitType::Decimal)
                        .to_string()
                        .code_str(),
                );
                break;
            }
        }
    } else {
        debug!(
            "Images are using {}, which is within the limit of {}.",
            space
                .get_appropriate_unit(UnitType::Decimal)
                .to_string()
                .code_str(),
            threshold
                .get_appropriate_unit(UnitType::Decimal)
                .to_string()
                .code_str(),
        );
    }

    // Update the state.
    state.images.clear();
    for (image_id, image_node) in polyforest {
        if !deleted_image_ids.contains(&image_id) {
            state.images.insert(
                image_id.clone(),
                state::Image {
                    parent_id: image_node.image_record.parent_id.clone(),
                    last_used_since_epoch: image_node.last_used_since_epoch,
                },
            );
        }
    }

    Ok(())
}

// Stream Docker or Podman events and vacuum when necessary
#[expect(clippy::type_complexity)]
pub fn run(
    settings: &Settings,
    state: &mut State,
    first_run: &mut bool,
    destructors: &Arc<Mutex<Vec<Box<dyn FnOnce() + Send>>>>,
) -> io::Result<()> {
    // Determine the threshold in bytes.
    #[cfg(not(target_os = "linux"))]
    let Threshold::Absolute(threshold) = settings.threshold;

    #[cfg(target_os = "linux")]
    let threshold = match settings.threshold {
        Threshold::Absolute(b) => b,

        #[cfg(target_os = "linux")]
        Threshold::Percentage(p) =>
        {
            #[expect(
                clippy::cast_precision_loss,
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss
            )]
            Byte::from_u128(
                (p * docker_root_dir_filesystem_size(settings.engine.as_ref())?.as_u128() as f64)
                    as u128,
            )
            .unwrap()
        }
    };

    // NOTE: Don't change this log line, since the test in the Homebrew formula
    // (https://github.com/Homebrew/homebrew-core/blob/HEAD/Formula/d/docuum.rb) relies on it.
    info!("Performing an initial vacuum on startup\u{2026}");

    let vacuum_and_save = |state: &mut State, first_run| {
        vacuum(
            state,
            first_run,
            threshold,
            settings.keep.as_ref(),
            settings.deletion_chunk_size,
            settings.min_age,
            settings.engine.as_ref(),
        )?;
        state::save(state)
    };
    vacuum_and_save(state, *first_run)?;
    *first_run = false;

    for event in settings.engine.read_events(destructors)? {
        let Event::Image(event) = event? else {
            vacuum_and_save(state, false)?;
            continue;
        };

        if event.r#type == "image" && event.action == "delete" {
            if let Some(image_id) = settings.engine.normalize_image_id(&event.id)
                && state.images.remove(&image_id).is_some()
            {
                state::save(state)?;
            }

            continue;
        }
        if event.action == "untag" {
            // Untagging does not increase image space usage
            continue;
        }
        if event.r#type != "container" && event.r#type != "image" {
            trace!("Skipping due to irrelevance.");
            continue;
        }

        // Inform the user that we're handling an event.
        debug!("Waking up\u{2026}");

        // Update the timestamp for this image.
        match touch_image(state, &event.id, true, settings.engine.as_ref())? {
            Touch::New => vacuum_and_save(state, false)?,
            // A removed image can already be back when its removal event is processed.
            _ if event.r#type == "image"
                && matches!(event.action.as_str(), "pull" | "loadfromarchive")
                && settings.engine.space_usage()? > threshold =>
            {
                vacuum_and_save(state, false)?;
            }
            Touch::Updated => state::save(state)?,
            Touch::Unchanged => {}
        }

        // Inform the user that we're done for now.
        debug!("Going back to sleep\u{2026}");
    }

    // The `for` loop above will only terminate if the engine's event stream stops
    Err(io::Error::other(format!(
        "{} terminated.",
        "docker system events".code_str(),
    )))
}

#[cfg(test)]
mod tests {
    use super::{
        Docker, Engine, Event, IMAGE_ID_CACHE_TTL, ImageIdCache, ImageNode, ImageRecord,
        LAST_USED_GRANULARITY, Podman, RepositoryTag, Touch, construct_polyforest,
        parse_docker_date, touch_image,
    };
    use crate::state::{self, State};
    use std::{
        collections::{HashMap, HashSet},
        ffi::OsStr,
        io,
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    #[test]
    fn engine_command_preserves_prefix_arguments() -> io::Result<()> {
        let docker = Docker::new("sudo docker --context 'test context'");
        let podman = Podman::new("sudo podman --connection 'test context'");
        let backends: [(&dyn Engine, [&str; 5]); 2] = [
            (
                &docker,
                ["docker", "--context", "test context", "image", "ls"],
            ),
            (
                &podman,
                ["podman", "--connection", "test context", "image", "ls"],
            ),
        ];

        for (engine, expected_args) in backends {
            let command = engine.engine_command(&["image", "ls"])?;
            assert_eq!(command.get_program(), OsStr::new("sudo"));
            assert_eq!(
                command.get_args().collect::<Vec<_>>(),
                expected_args.map(OsStr::new),
            );
        }

        Ok(())
    }

    #[test]
    fn engine_command_rejects_missing_executable() {
        for engine in [Docker::new(""), Docker::new("''")] {
            let error = engine.engine_command(&["--version"]).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn podman_container_commit_requests_an_image_rescan() {
        let podman = Podman::new(&String::from("podman"));
        let commit = br#"{"Type":"container","Status":"commit","ID":"source-container"}"#;
        assert!(matches!(
            podman.parse_events(commit.as_slice()).next(),
            Some(Ok(Event::RescanImages)),
        ));

        let unrelated = br#"{"Type":"pod","Status":"commit","ID":"other"}"#;
        assert!(podman.parse_events(unrelated.as_slice()).next().is_none());
    }

    #[test]
    fn podman_event_stream_propagates_read_errors() {
        let podman = Podman::new(&String::from("podman"));
        let input: &[u8] = b"malformed JSON\n\xff\n";
        let Some(Err(error)) = podman.parse_events(input).next() else {
            panic!("Expected a read error for the invalid UTF-8 line.");
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn podman_container_event_uses_valid_image_id_without_inspection() {
        let podman = Podman::new("");
        let image = "A".repeat(64);
        let input = format!(
            r#"{{"Type":"container","Status":"start","ID":"container","Image":"{image}"}}"#,
        );
        let Some(Ok(Event::Image(event))) = podman.parse_events(input.as_bytes()).next() else {
            panic!("Expected the event's image ID to be used without a lookup.");
        };
        assert_eq!(event.id, format!("sha256:{}", image.to_ascii_lowercase()));
        assert_eq!(event.action, "start");
    }

    #[cfg(unix)]
    #[test]
    fn podman_container_events_fall_back_to_image_name_after_auto_removal() {
        let script = r#"
            case "$1 $2 $5" in
                'container inspect present') printf '%064d\n' 1 ;;
                'container inspect auto-removed') printf 'No such container\n' >&2; exit 1 ;;
                'image inspect docker.io/library/alpine:latest') printf '%064d\n' 2 ;;
                *) exit 2 ;;
            esac
        "#;
        let podman = Podman::new(&shell_words::join(["sh", "-c", script, "mock-engine"]));
        let input = br#"{"Type":"container","Status":"start","ID":"present","Image":"docker.io/library/alpine:latest"}
{"Type":"container","Status":"died","ID":"auto-removed","Image":"docker.io/library/alpine:latest"}"#;
        let events = podman
            .parse_events(input.as_slice())
            .map(|event| match event {
                Ok(Event::Image(event)) => (event.action, event.id),
                other => panic!("Expected a container image event, got {other:?}."),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            events,
            [
                (String::from("start"), format!("sha256:{:064}", 1_u8)),
                (String::from("die"), format!("sha256:{:064}", 2_u8)),
            ],
        );
    }

    #[test]
    fn podman_image_events_skip_invalid_ids() -> serde_json::Result<()> {
        let podman = Podman::new(&String::from("podman"));
        let malformed_id = "z".repeat(64);
        let valid_id = "A".repeat(64);
        let input = ["", &malformed_id, &valid_id]
            .into_iter()
            .map(|id| {
                serde_json::to_string(&HashMap::from([
                    ("Type", "image"),
                    ("Status", "pull"),
                    ("ID", id),
                    ("Name", "localhost/docuum-test:latest"),
                ]))
            })
            .collect::<serde_json::Result<Vec<_>>>()?
            .join("\n");
        let mut events = podman.parse_events(input.as_bytes());
        let expected_id = format!("sha256:{}", valid_id.to_ascii_lowercase());
        let Some(Ok(Event::Image(event))) = events.next() else {
            panic!("Expected an image event for the valid ID.");
        };
        assert_eq!(event.id, expected_id);
        assert!(events.next().is_none());

        Ok(())
    }

    #[test]
    fn uninspectable_container_statuses_are_container_statuses() {
        let backends: [&dyn Engine; 2] = [&Docker::new("docker"), &Podman::new("podman")];
        for engine in backends {
            assert!(
                engine
                    .get_uninspectable_container_statuses()
                    .iter()
                    .all(|status| engine.get_container_statuses().contains(status)),
            );
        }
    }

    // Resolve any image to a fixed ID, for testing `ImageIdCache`.
    fn resolve_to(image_id: &str) -> impl FnOnce(&str) -> io::Result<String> {
        move |_| Ok(image_id.to_owned())
    }

    #[test]
    fn image_id_cache_hit() -> io::Result<()> {
        let mut cache = ImageIdCache::new();
        let now = Instant::now();

        assert_eq!(cache.get("alpine", now, resolve_to("id-0"))?, "id-0");
        assert_eq!(
            cache.get("alpine", now + IMAGE_ID_CACHE_TTL / 2, |_| {
                panic!("The cached ID should have been used.")
            })?,
            "id-0",
        );

        Ok(())
    }

    #[test]
    fn image_id_cache_expiry() -> io::Result<()> {
        let mut cache = ImageIdCache::new();
        let now = Instant::now();

        assert_eq!(cache.get("alpine", now, resolve_to("id-0"))?, "id-0");
        assert_eq!(
            cache.get("alpine", now + IMAGE_ID_CACHE_TTL, resolve_to("id-1"))?,
            "id-1",
        );

        Ok(())
    }

    #[test]
    fn image_id_cache_eviction() -> io::Result<()> {
        let mut cache = ImageIdCache::new();
        let now = Instant::now();

        cache.get("alpine", now, resolve_to("id-0"))?;
        cache.get("debian", now + IMAGE_ID_CACHE_TTL, resolve_to("id-1"))?;

        assert_eq!(cache.entries.len(), 1);
        assert!(cache.entries.contains_key("debian"));

        Ok(())
    }

    #[test]
    fn image_id_cache_clear() -> io::Result<()> {
        let mut cache = ImageIdCache::new();
        let now = Instant::now();

        cache.get("alpine", now, resolve_to("id-0"))?;
        cache.clear();

        assert_eq!(cache.get("alpine", now, resolve_to("id-1"))?, "id-1");

        Ok(())
    }

    #[test]
    fn image_id_cache_error() {
        let mut cache = ImageIdCache::new();
        let now = Instant::now();

        assert!(
            cache
                .get("alpine", now, |_| Err(io::Error::other("No such image.")))
                .is_err(),
        );
        assert!(cache.entries.is_empty());
    }

    // Construct a state containing a single image with the given last-used timestamp.
    fn state_with_image(image_id: &str, last_used_since_epoch: Duration) -> State {
        let mut images = HashMap::new();
        images.insert(
            image_id.to_owned(),
            state::Image {
                parent_id: None,
                last_used_since_epoch,
            },
        );
        State { images }
    }

    #[test]
    fn touch_image_recent() -> io::Result<()> {
        let image_id = "sha256:fe6ac15c7fac4b9b3a4c7c6eba0b1c8e0e3d2b3a1b0c9d8e7f6a5b4c3d2e1f0a";
        let last_used = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?;
        let mut state = state_with_image(image_id, last_used);
        let engine = Docker::new("docker");

        assert_eq!(
            touch_image(&mut state, image_id, false, &engine)?,
            Touch::Unchanged,
        );
        assert_eq!(state.images[image_id].last_used_since_epoch, last_used);

        Ok(())
    }

    #[test]
    fn touch_image_stale() -> io::Result<()> {
        let image_id = "sha256:fe6ac15c7fac4b9b3a4c7c6eba0b1c8e0e3d2b3a1b0c9d8e7f6a5b4c3d2e1f0a";
        let last_used = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .saturating_sub(LAST_USED_GRANULARITY);
        let mut state = state_with_image(image_id, last_used);
        let engine = Docker::new("docker");
        assert_eq!(
            touch_image(&mut state, image_id, false, &engine)?,
            Touch::Updated,
        );
        assert!(state.images[image_id].last_used_since_epoch > last_used);

        Ok(())
    }

    #[test]
    fn touch_image_future() -> io::Result<()> {
        let image_id = "sha256:fe6ac15c7fac4b9b3a4c7c6eba0b1c8e0e3d2b3a1b0c9d8e7f6a5b4c3d2e1f0a";
        let last_used = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            + Duration::from_hours(1);
        let mut state = state_with_image(image_id, last_used);
        let engine = Docker::new("docker");

        assert_eq!(
            touch_image(&mut state, image_id, false, &engine)?,
            Touch::Updated,
        );
        assert!(state.images[image_id].last_used_since_epoch < last_used);

        Ok(())
    }

    #[test]
    fn parse_docker_date_valid() {
        assert_eq!(
            parse_docker_date("2022-02-25 12:53:30 -0800 PST").unwrap(),
            Duration::from_secs(1_645_822_410),
        );
    }

    #[test]
    fn parse_docker_date_before_unix_epoch() {
        assert_eq!(
            parse_docker_date("0001-01-01 00:00:00 +0000 UTC").unwrap(),
            Duration::ZERO,
        );
    }

    #[test]
    fn parse_docker_date_invalid() {
        assert!(parse_docker_date("invalid").is_err());
    }

    #[test]
    fn construct_polyforest_empty() -> io::Result<()> {
        let state = State {
            images: HashMap::new(),
        };

        let image_records = HashMap::new();
        let image_ids_in_use = HashSet::new();
        let image_graph = construct_polyforest(&state, true, &image_records, &image_ids_in_use)?;

        assert_eq!(0, image_graph.len());

        Ok(())
    }

    #[test]
    fn construct_polyforest_single_image() -> io::Result<()> {
        let image_id = "id-0";

        let mut images = HashMap::new();
        images.insert(
            image_id.to_owned(),
            state::Image {
                parent_id: None,
                last_used_since_epoch: Duration::from_secs(42),
            },
        );

        let state = State { images };

        let image_record = ImageRecord {
            parent_id: None,
            created_since_epoch: Duration::from_secs(100),
            repository_tags: vec![RepositoryTag {
                repository: String::from("alpine"),
                tag: String::from("latest"),
            }],
        };

        let mut image_records = HashMap::new();
        image_records.insert(image_id.to_owned(), image_record.clone());
        let image_ids_in_use = HashSet::new();
        let image_graph = construct_polyforest(&state, true, &image_records, &image_ids_in_use)?;

        assert_eq!(1, image_graph.len());

        assert_eq!(
            Some(&ImageNode {
                image_record,
                last_used_since_epoch: Duration::from_secs(42),
                ancestors: 0,
            }),
            image_graph.get(image_id),
        );

        Ok(())
    }

    #[test]
    fn construct_polyforest_single_image_missing_state() -> io::Result<()> {
        let image_id = "id-0";
        let images = HashMap::new();
        let state = State { images };

        let image_record = ImageRecord {
            parent_id: None,
            created_since_epoch: Duration::from_secs(100),
            repository_tags: vec![RepositoryTag {
                repository: String::from("alpine"),
                tag: String::from("latest"),
            }],
        };

        let mut image_records = HashMap::new();
        image_records.insert(image_id.to_owned(), image_record.clone());
        let image_ids_in_use = HashSet::new();
        let image_graph = construct_polyforest(&state, true, &image_records, &image_ids_in_use)?;

        assert_eq!(1, image_graph.len());

        assert_eq!(
            Some(&ImageNode {
                image_record,
                last_used_since_epoch: Duration::from_secs(100),
                ancestors: 0,
            }),
            image_graph.get(image_id),
        );

        Ok(())
    }

    #[test]
    fn construct_polyforest_parent_child_increasing_timestamps() -> io::Result<()> {
        let image_id_0 = "id-0";
        let image_id_1 = "id-1";

        let mut images = HashMap::new();
        images.insert(
            image_id_0.to_owned(),
            state::Image {
                parent_id: None,
                last_used_since_epoch: Duration::from_secs(42),
            },
        );
        images.insert(
            image_id_1.to_owned(),
            state::Image {
                parent_id: Some(image_id_0.to_owned()),
                last_used_since_epoch: Duration::from_secs(43),
            },
        );

        let state = State { images };

        let image_record_0 = ImageRecord {
            parent_id: None,
            created_since_epoch: Duration::from_secs(100),
            repository_tags: vec![RepositoryTag {
                repository: String::from("alpine"),
                tag: String::from("latest"),
            }],
        };

        let image_record_1 = ImageRecord {
            parent_id: Some(image_id_0.to_owned()),
            created_since_epoch: Duration::from_secs(101),
            repository_tags: vec![RepositoryTag {
                repository: String::from("debian"),
                tag: String::from("latest"),
            }],
        };

        let mut image_records = HashMap::new();
        image_records.insert(image_id_0.to_owned(), image_record_0.clone());
        image_records.insert(image_id_1.to_owned(), image_record_1.clone());
        let image_ids_in_use = HashSet::new();
        let image_graph = construct_polyforest(&state, true, &image_records, &image_ids_in_use)?;

        assert_eq!(2, image_graph.len());

        assert_eq!(
            Some(&ImageNode {
                image_record: image_record_0,
                last_used_since_epoch: Duration::from_secs(43),
                ancestors: 0,
            }),
            image_graph.get(image_id_0),
        );

        assert_eq!(
            Some(&ImageNode {
                image_record: image_record_1,
                last_used_since_epoch: Duration::from_secs(43),
                ancestors: 1,
            }),
            image_graph.get(image_id_1),
        );

        Ok(())
    }

    #[test]
    fn construct_polyforest_parent_child_decreasing_timestamps() -> io::Result<()> {
        let image_id_0 = "id-0";
        let image_id_1 = "id-1";

        let mut images = HashMap::new();
        images.insert(
            image_id_0.to_owned(),
            state::Image {
                parent_id: None,
                last_used_since_epoch: Duration::from_secs(43),
            },
        );
        images.insert(
            image_id_1.to_owned(),
            state::Image {
                parent_id: Some(image_id_0.to_owned()),
                last_used_since_epoch: Duration::from_secs(42),
            },
        );

        let state = State { images };

        let image_record_0 = ImageRecord {
            parent_id: None,
            created_since_epoch: Duration::from_secs(100),
            repository_tags: vec![RepositoryTag {
                repository: String::from("alpine"),
                tag: String::from("latest"),
            }],
        };

        let image_record_1 = ImageRecord {
            parent_id: Some(image_id_0.to_owned()),
            created_since_epoch: Duration::from_secs(101),
            repository_tags: vec![RepositoryTag {
                repository: String::from("debian"),
                tag: String::from("latest"),
            }],
        };

        let mut image_records = HashMap::new();
        image_records.insert(image_id_0.to_owned(), image_record_0.clone());
        image_records.insert(image_id_1.to_owned(), image_record_1.clone());
        let image_ids_in_use = HashSet::new();
        let image_graph = construct_polyforest(&state, true, &image_records, &image_ids_in_use)?;

        assert_eq!(2, image_graph.len());

        assert_eq!(
            Some(&ImageNode {
                image_record: image_record_0,
                last_used_since_epoch: Duration::from_secs(43),
                ancestors: 0,
            }),
            image_graph.get(image_id_0),
        );

        assert_eq!(
            Some(&ImageNode {
                image_record: image_record_1,
                last_used_since_epoch: Duration::from_secs(42),
                ancestors: 1,
            }),
            image_graph.get(image_id_1),
        );

        Ok(())
    }

    #[test]
    fn construct_polyforest_grandparent_parent_child_increasing_timestamps() -> io::Result<()> {
        let image_id_0 = "id-0";
        let image_id_1 = "id-1";
        let image_id_2 = "id-2";

        let mut images = HashMap::new();
        images.insert(
            image_id_0.to_owned(),
            state::Image {
                parent_id: None,
                last_used_since_epoch: Duration::from_secs(42),
            },
        );
        images.insert(
            image_id_1.to_owned(),
            state::Image {
                parent_id: Some(image_id_0.to_owned()),
                last_used_since_epoch: Duration::from_secs(43),
            },
        );
        images.insert(
            image_id_2.to_owned(),
            state::Image {
                parent_id: Some(image_id_1.to_owned()),
                last_used_since_epoch: Duration::from_secs(44),
            },
        );

        let state = State { images };

        let image_record_0 = ImageRecord {
            parent_id: None,
            created_since_epoch: Duration::from_secs(100),
            repository_tags: vec![RepositoryTag {
                repository: String::from("alpine"),
                tag: String::from("latest"),
            }],
        };

        let image_record_1 = ImageRecord {
            parent_id: Some(image_id_0.to_owned()),
            created_since_epoch: Duration::from_secs(101),
            repository_tags: vec![RepositoryTag {
                repository: String::from("debian"),
                tag: String::from("latest"),
            }],
        };

        let image_record_2 = ImageRecord {
            parent_id: Some(image_id_1.to_owned()),
            created_since_epoch: Duration::from_secs(102),
            repository_tags: vec![RepositoryTag {
                repository: String::from("ubuntu"),
                tag: String::from("latest"),
            }],
        };

        let mut image_records = HashMap::new();
        image_records.insert(image_id_0.to_owned(), image_record_0.clone());
        image_records.insert(image_id_1.to_owned(), image_record_1.clone());
        image_records.insert(image_id_2.to_owned(), image_record_2.clone());
        let image_ids_in_use = HashSet::new();
        let image_graph = construct_polyforest(&state, true, &image_records, &image_ids_in_use)?;

        assert_eq!(3, image_graph.len());

        assert_eq!(
            Some(&ImageNode {
                image_record: image_record_0,
                last_used_since_epoch: Duration::from_secs(44),
                ancestors: 0,
            }),
            image_graph.get(image_id_0),
        );

        assert_eq!(
            Some(&ImageNode {
                image_record: image_record_1,
                last_used_since_epoch: Duration::from_secs(44),
                ancestors: 1,
            }),
            image_graph.get(image_id_1),
        );

        assert_eq!(
            Some(&ImageNode {
                image_record: image_record_2,
                last_used_since_epoch: Duration::from_secs(44),
                ancestors: 2,
            }),
            image_graph.get(image_id_2),
        );

        Ok(())
    }

    #[test]
    fn construct_polyforest_grandparent_parent_child_decreasing_timestamps() -> io::Result<()> {
        let image_id_0 = "id-0";
        let image_id_1 = "id-1";
        let image_id_2 = "id-2";

        let mut images = HashMap::new();
        images.insert(
            image_id_0.to_owned(),
            state::Image {
                parent_id: None,
                last_used_since_epoch: Duration::from_secs(44),
            },
        );
        images.insert(
            image_id_1.to_owned(),
            state::Image {
                parent_id: Some(image_id_0.to_owned()),
                last_used_since_epoch: Duration::from_secs(43),
            },
        );
        images.insert(
            image_id_2.to_owned(),
            state::Image {
                parent_id: Some(image_id_1.to_owned()),
                last_used_since_epoch: Duration::from_secs(42),
            },
        );

        let state = State { images };

        let image_record_0 = ImageRecord {
            parent_id: None,
            created_since_epoch: Duration::from_secs(100),
            repository_tags: vec![RepositoryTag {
                repository: String::from("alpine"),
                tag: String::from("latest"),
            }],
        };

        let image_record_1 = ImageRecord {
            parent_id: Some(image_id_0.to_owned()),
            created_since_epoch: Duration::from_secs(101),
            repository_tags: vec![RepositoryTag {
                repository: String::from("debian"),
                tag: String::from("latest"),
            }],
        };

        let image_record_2 = ImageRecord {
            parent_id: Some(image_id_1.to_owned()),
            created_since_epoch: Duration::from_secs(102),
            repository_tags: vec![RepositoryTag {
                repository: String::from("ubuntu"),
                tag: String::from("latest"),
            }],
        };

        let mut image_records = HashMap::new();
        image_records.insert(image_id_0.to_owned(), image_record_0.clone());
        image_records.insert(image_id_1.to_owned(), image_record_1.clone());
        image_records.insert(image_id_2.to_owned(), image_record_2.clone());
        let image_ids_in_use = HashSet::new();
        let image_graph = construct_polyforest(&state, true, &image_records, &image_ids_in_use)?;

        assert_eq!(3, image_graph.len());

        assert_eq!(
            Some(&ImageNode {
                image_record: image_record_0,
                last_used_since_epoch: Duration::from_secs(44),
                ancestors: 0,
            }),
            image_graph.get(image_id_0),
        );

        assert_eq!(
            Some(&ImageNode {
                image_record: image_record_1,
                last_used_since_epoch: Duration::from_secs(43),
                ancestors: 1,
            }),
            image_graph.get(image_id_1),
        );

        assert_eq!(
            Some(&ImageNode {
                image_record: image_record_2,
                last_used_since_epoch: Duration::from_secs(42),
                ancestors: 2,
            }),
            image_graph.get(image_id_2),
        );

        Ok(())
    }

    #[test]
    fn construct_polyforest_multiple_children() -> io::Result<()> {
        let image_id_0 = "id-0";
        let image_id_1 = "id-1";
        let image_id_2 = "id-2";

        let mut images = HashMap::new();
        images.insert(
            image_id_0.to_owned(),
            state::Image {
                parent_id: None,
                last_used_since_epoch: Duration::from_secs(43),
            },
        );
        images.insert(
            image_id_1.to_owned(),
            state::Image {
                parent_id: Some(image_id_0.to_owned()),
                last_used_since_epoch: Duration::from_secs(42),
            },
        );
        images.insert(
            image_id_2.to_owned(),
            state::Image {
                parent_id: Some(image_id_0.to_owned()),
                last_used_since_epoch: Duration::from_secs(44),
            },
        );

        let state = State { images };

        let image_record_0 = ImageRecord {
            parent_id: None,
            created_since_epoch: Duration::from_secs(100),
            repository_tags: vec![RepositoryTag {
                repository: String::from("alpine"),
                tag: String::from("latest"),
            }],
        };

        let image_record_1 = ImageRecord {
            parent_id: Some(image_id_0.to_owned()),
            created_since_epoch: Duration::from_secs(101),
            repository_tags: vec![RepositoryTag {
                repository: String::from("debian"),
                tag: String::from("latest"),
            }],
        };

        let image_record_2 = ImageRecord {
            parent_id: Some(image_id_0.to_owned()),
            created_since_epoch: Duration::from_secs(102),
            repository_tags: vec![RepositoryTag {
                repository: String::from("ubuntu"),
                tag: String::from("latest"),
            }],
        };

        let mut image_records = HashMap::new();
        image_records.insert(image_id_0.to_owned(), image_record_0.clone());
        image_records.insert(image_id_1.to_owned(), image_record_1.clone());
        image_records.insert(image_id_2.to_owned(), image_record_2.clone());
        let image_ids_in_use = HashSet::new();
        let image_graph = construct_polyforest(&state, true, &image_records, &image_ids_in_use)?;

        assert_eq!(3, image_graph.len());

        assert_eq!(
            Some(&ImageNode {
                image_record: image_record_0,
                last_used_since_epoch: Duration::from_secs(44),
                ancestors: 0,
            }),
            image_graph.get(image_id_0),
        );

        assert_eq!(
            Some(&ImageNode {
                image_record: image_record_1,
                last_used_since_epoch: Duration::from_secs(42),
                ancestors: 1,
            }),
            image_graph.get(image_id_1),
        );

        assert_eq!(
            Some(&ImageNode {
                image_record: image_record_2,
                last_used_since_epoch: Duration::from_secs(44),
                ancestors: 1,
            }),
            image_graph.get(image_id_2),
        );

        Ok(())
    }
}
