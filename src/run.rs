use crate::{
    Settings, Threshold,
    format::CodeStr,
    state::{self, State},
};
use crate::{run_command, spawn_command};
use byte_unit::{Byte, UnitType};
use chrono::{DateTime, Utc};
use log::{debug, error, info, trace, warn};
use regex::RegexSet;
use serde::{Deserialize, Serialize};
use std::{
    cmp::max,
    collections::{HashMap, HashSet, hash_map::Entry},
    io::{self, BufRead, BufReader},
    ops::Deref,
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[cfg(target_os = "linux")]
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use sysinfo::{Disk, Disks};

// When querying Docker for the image IDs corresponding to a list of container IDs, this is the
// maximum number of container IDs to query at once.
const CONTAINER_IDS_CHUNK_SIZE: usize = 100;

// How long a cached image ID remains valid. Image events also invalidate the cache, so this only
// bounds staleness for changes that Docker doesn't report as events. It should exceed common
// healthcheck intervals, since each healthcheck produces several container events.
const IMAGE_ID_CACHE_TTL: Duration = Duration::from_mins(5);

// Last-used timestamps are only updated once they're at least this old, which bounds how often the
// state is persisted when an image is used repeatedly (e.g., by healthchecks)
// [tag:last_used_granularity].
const LAST_USED_GRANULARITY: Duration = Duration::from_mins(1);

pub trait Engine {
    fn get_uninspectable_container_statuses(&self) -> &'static [&'static str];
    fn get_container_statuses(&self) -> &'static [&'static str];
    fn list_image_records(&self, state: &State) -> io::Result<HashMap<String, ImageRecord>>;
    fn parent_id(&self, state: &State, image_id: &str) -> io::Result<Option<String>>;
    fn image_ids_in_use(&self) -> io::Result<HashSet<String>>;
    fn space_usage(&self) -> io::Result<Byte>;
    fn delete_image(&self, image: &str) -> io::Result<()>;
    fn read_events(
        &self,
        destructors: &Arc<Mutex<Vec<Box<dyn FnOnce() + Send>>>>,
    ) -> Box<dyn Iterator<Item = Event> + '_>;
    fn image_id(&self, image: &str) -> io::Result<String>;
}

pub struct Docker {}

pub struct Podman {}

impl Docker {
    pub fn new() -> Docker {
        Docker {}
    }
}

impl Podman {
    pub fn new() -> Podman {
        Podman {}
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
    // Query Docker for all the images.
    fn list_image_records(&self, state: &State) -> io::Result<HashMap<String, ImageRecord>> {
        // Get the IDs and creation timestamps of all the images.
        let output = run_command!(
            "docker",
            "image",
            "ls",
            "--all",
            "--no-trunc",
            "--format",
            "{{.ID}}\\t{{.Repository}}\\t{{.Tag}}\\t{{.CreatedAt}}",
        )?;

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

                match image_records.entry(id.to_owned()) {
                    Entry::Occupied(mut entry) => {
                        (entry.get_mut()).repository_tags.push(repository_tag);
                    }
                    Entry::Vacant(entry) => {
                        entry.insert(ImageRecord {
                            parent_id: self.parent_id(state, id)?,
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

    // Get the ID of the parent of an image (if the parent exists), querying Docker if necessary.
    fn parent_id(&self, state: &State, image_id: &str) -> io::Result<Option<String>> {
        // If we already know the parent, just return it.
        if let Some(image) = state.images.get(image_id) {
            return Ok(image.parent_id.clone());
        }

        let output = run_command!(
            "docker",
            "image",
            "inspect",
            "--format",
            "{{.Parent}}",
            image_id
        )?;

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

    fn image_ids_in_use(&self) -> io::Result<HashSet<String>> {
        // Query Docker for all the container IDs.
        let container_ids_output = Command::new("docker")
            .args(
                ["container", "ls", "--all"]
                    .into_iter()
                    .map(std::string::ToString::to_string)
                    .chain(
                        self.get_container_statuses()
                            .iter()
                            .filter(|&&status| {
                                !self
                                    .get_uninspectable_container_statuses()
                                    .contains(&status)
                            })
                            .flat_map(|&status| {
                                [String::from("--filter"), format!("status={status}")]
                            }),
                    )
                    .chain(
                        ["--no-trunc", "--format", "{{.ID}}"]
                            .into_iter()
                            .map(std::string::ToString::to_string),
                    )
                    .collect::<Vec<String>>(),
            )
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

        // Group the container IDs into chunks and query Docker for the image IDs for each chunk.
        let mut image_ids = HashSet::new();
        for chunk in container_ids.chunks(CONTAINER_IDS_CHUNK_SIZE) {
            // Query Docker for the image IDs for this chunk.
            let image_ids_output = Command::new("docker")
                .args(
                    ["container", "inspect", "--format", "{{.Image}}"]
                        .iter()
                        .map(Deref::deref)
                        .chain(chunk.iter().map(AsRef::as_ref)),
                )
                .stderr(Stdio::inherit())
                .output()?;

            // Ensure the command succeeded.
            if !image_ids_output.status.success() {
                return Err(io::Error::other(
                    "Unable to determine IDs of images currently in use by containers.",
                ));
            }

            // Interpret the output bytes as UTF-8 and parse the lines.
            image_ids.extend(
                String::from_utf8(image_ids_output.stdout)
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
                    })?,
            );
        }

        Ok(image_ids)
    }

    // Get the total space used by Docker images.
    #[expect(clippy::map_err_ignore)]
    fn space_usage(&self) -> io::Result<Byte> {
        let output = run_command!("docker", "system", "df", "--format", "{{json .}}")?;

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

    // Delete a Docker image.
    fn delete_image(&self, image: &str) -> io::Result<()> {
        info!("Deleting image {}\u{2026}", image.code_str());

        let mut child = spawn_command!("docker", "image", "rm", "--force", "--no-prune", image)?;

        // Ensure the command succeeded.
        if !child.wait()?.success() {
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
    ) -> Box<dyn Iterator<Item = Event> + '_> {
        // Spawn `docker system events --format '{{json .}}'`.
        let mut child =
            spawn_command!("docker", "system", "events", "--format", "{{json .}}").unwrap();

        // Buffer the data as we read it line-by-line. The `unwrap` is safe due to [ref:stdout].
        let reader = BufReader::new(child.stdout.take().unwrap());

        // When this run is done (e.g., due to an error) or when a termination signal is received, kill
        // the child process.
        destructors.lock().unwrap().push(Box::new(move || {
            if let Err(error) = child.kill() {
                error!("{error}");
            } else if let Err(error) = child.wait() {
                error!("{error}");
            }
        }));

        info!("Listening for Docker events\u{2026}");

        Box::new(reader.lines().filter_map(|line_option| {
            let line = line_option.unwrap();

            trace!("Incoming event: {}", line.code_str());

            match serde_json::from_str::<DockerEvent>(&line) {
                Ok(event) => {
                    trace!("Parsed as: {}", format!("{event:?}").code_str());
                    let cid = event.actor.id.clone();
                    let image_name = cid.as_str();
                    Some(Event {
                        r#type: event.r#type,
                        action: event.action,
                        actor: event.actor,
                        id: self.image_id(image_name).unwrap(),
                    })
                }
                Err(error) => {
                    trace!("Skipping due to: {error}");
                    None
                }
            }
        }))
    }

    // Ask Docker for the ID of an image.
    fn image_id(&self, image: &str) -> io::Result<String> {
        // Query Docker for the image ID.
        let output = run_command!("docker", "image", "inspect", "--format", "{{.ID}}", image)?;

        // Ensure the command succeeded.
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "Unable to determine ID of image {}.",
                image.code_str(),
            )));
        }

        // Interpret the output bytes as UTF-8 and trim any leading/trailing whitespace.
        String::from_utf8(output.stdout)
            .map(|output| output.trim().to_owned())
            .map_err(io::Error::other)
    }
}

impl Engine for Podman {
    fn get_uninspectable_container_statuses(&self) -> &'static [&'static str] {
        &["removing"]
    }
    fn get_container_statuses(&self) -> &'static [&'static str] {
        &["created", "exited", "paused", "removing", "running"]
    }
    fn list_image_records(&self, state: &State) -> io::Result<HashMap<String, ImageRecord>> {
        // Get the IDs and creation timestamps of all the images.
        let output = run_command!(
            "podman",
            "image",
            "ls",
            "--all",
            "--no-trunc",
            "--format",
            "{{.ID}}\\t{{.Repository}}\\t{{.Tag}}\\t{{.CreatedAt}}",
        )?;

        debug!("{}", String::from_utf8(output.clone().stdout).unwrap());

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

                match image_records.entry(id.to_owned()) {
                    Entry::Occupied(mut entry) => {
                        (entry.get_mut()).repository_tags.push(repository_tag);
                    }
                    Entry::Vacant(entry) => {
                        entry.insert(ImageRecord {
                            parent_id: self.parent_id(state, id)?,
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

    // Get the ID of the parent of an image (if the parent exists), querying Docker if necessary.
    fn parent_id(&self, _state: &State, _image_id: &str) -> io::Result<Option<String>> {
        // no need for parent shit in podman
        return Ok(None);
        // // If we already know the parent, just return it.
        // if let Some(image) = state.images.get(image_id) {
        //     return Ok(image.parent_id.clone());
        // }

        // let output = run_command!(
        //     "podman",
        //     "image",
        //     "inspect",
        //     "--format",
        //     "{{.Parent}}",
        //     image_id
        // )?;

        // // Ensure the command succeeded.
        // if !output.status.success() {
        //     // [tag:missing_parent_behavior] When the image doesn't have a
        //     // `Parent`, Docker Engine API v1.52 (which ships with Docker Engine
        //     // v29.0) and higher omit it. Previous versions return empty string.
        //     if let Ok(output_err) = String::from_utf8(output.stderr) {
        //         if output_err.contains("map has no entry for key \"Parent\"") {
        //             return Ok(None);
        //         }

        //         return Err(io::Error::other(format!(
        //             "{}Unable to determine ID of the parent of image {}.",
        //             output_err,
        //             image_id.code_str(),
        //         )));
        //     }

        //     return Err(io::Error::other(format!(
        //         "Unable to determine ID of the parent of image {}.",
        //         image_id.code_str(),
        //     )));
        // }

        // // Interpret the output bytes as UTF-8 and trim any leading/trailing whitespace.
        // String::from_utf8(output.stdout)
        //     .map(|output| {
        //         let trimmed_output = output.trim();

        //         // [ref:missing_parent_behavior] Does the image even have a parent?
        //         if trimmed_output.is_empty() {
        //             None
        //         } else {
        //             Some(trimmed_output.to_owned())
        //         }
        //     })
        //     .map_err(io::Error::other)
    }

    fn image_ids_in_use(&self) -> io::Result<HashSet<String>> {
        // Query Docker for all the container IDs.
        let mut cmd = Command::new("podman");
        cmd.args(
            ["container", "ls", "--all"]
                .into_iter()
                .map(std::string::ToString::to_string)
                .chain(
                    self.get_container_statuses()
                        .iter()
                        .filter(|&&status| {
                            !self
                                .get_uninspectable_container_statuses()
                                .contains(&status)
                        })
                        .flat_map(|&status| [String::from("--filter"), format!("status={status}")]),
                )
                .chain(
                    ["--no-trunc", "--format", "{{.ID}}"]
                        .into_iter()
                        .map(std::string::ToString::to_string),
                )
                .collect::<Vec<String>>(),
        )
        .stderr(Stdio::inherit());
        let command = std::iter::once(cmd.get_program())
            .chain(cmd.get_args())
            .map(|arg| shell_escape::escape(arg.to_string_lossy()))
            .collect::<Vec<_>>()
            .join(" ");

        debug!("Running command: {}", command);
        let container_ids_output = cmd.output()?;
        debug!("output: {:?}", container_ids_output);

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

        // Group the container IDs into chunks and query Docker for the image IDs for each chunk.
        let mut image_ids = HashSet::new();
        for chunk in container_ids.chunks(CONTAINER_IDS_CHUNK_SIZE) {
            // Query Docker for the image IDs for this chunk.
            let image_ids_output = Command::new("podman")
                .args(
                    ["container", "inspect", "--format", "{{.Image}}"]
                        .iter()
                        .map(Deref::deref)
                        .chain(chunk.iter().map(AsRef::as_ref)),
                )
                .stderr(Stdio::inherit())
                .output()?;

            // Ensure the command succeeded.
            if !image_ids_output.status.success() {
                return Err(io::Error::other(
                    "Unable to determine IDs of images currently in use by containers.",
                ));
            }

            // Interpret the output bytes as UTF-8 and parse the lines.
            image_ids.extend(
                String::from_utf8(image_ids_output.stdout)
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
                    })?,
            );
        }

        Ok(image_ids)
    }

    // Get the total space used by Docker images.
    #[expect(clippy::map_err_ignore)]
    fn space_usage(&self) -> io::Result<Byte> {
        let output = run_command!("podman", "system", "df", "--format", "{{json .}}")?;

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
                            return Byte::parse_str(&space_record.size, true).map_err(|_| {
                                io::Error::other(format!(
                                    "Unable to parse {} from {}.",
                                    space_record.size.code_str(),
                                    "podman system df".code_str(),
                                ))
                            });
                        }
                    }
                }

                Err(io::Error::other(format!(
                    "Unable to parse output of {}: {}",
                    "podman system df".code_str(),
                    output.code_str(),
                )))
            })
    }

    // Delete a Docker image.
    fn delete_image(&self, image: &str) -> io::Result<()> {
        info!("Deleting image {}\u{2026}", image.code_str());
        error!("podman prune is not a good thing!");

        let mut child = spawn_command!("podman", "image", "rm", "--no-prune", image)?;

        // Ensure the command succeeded.
        if !child.wait()?.success() {
            error!("Unable to delete image {}.", image.code_str());
            return Err(io::Error::other(format!(
                "Unable to delete image {}.",
                image.code_str(),
            )));
        }

        let space = self.space_usage()?;
        info!(
            "Docker images are currently using {}",
            space
                .get_appropriate_unit(UnitType::Decimal)
                .to_string()
                .code_str(),
        );

        Ok(())
    }

    fn read_events(
        &self,
        destructors: &Arc<Mutex<Vec<Box<dyn FnOnce() + Send>>>>,
    ) -> Box<dyn Iterator<Item = Event> + '_> {
        // Spawn `docker system events --format '{{json .}}'`.
        let mut child =
            spawn_command!("podman", "system", "events", "--format", "{{json .}}").unwrap();

        // Buffer the data as we read it line-by-line. The `unwrap` is safe due to [ref:stdout].
        let reader = BufReader::new(child.stdout.take().unwrap());

        // When this run is done (e.g., due to an error) or when a termination signal is received, kill
        // the child process.
        destructors.lock().unwrap().push(Box::new(move || {
            if let Err(error) = child.kill() {
                error!("{error}");
            } else if let Err(error) = child.wait() {
                error!("{error}");
            }
        }));

        info!("Listening for Podman events\u{2026}");

        Box::new(reader.lines().filter_map(|line_option| {
            let line = line_option.unwrap();

            debug!("Incoming event: {}", line.code_str());

            trace!("Incoming event: {}", line.code_str());

            #[derive(Deserialize, Serialize, Debug)]
            struct Status {
                #[serde(rename = "Status")]
                status: String,
            }

            match serde_json::from_str::<Status>(&line) {
                Ok(status) => match status.status.as_str() {
                    // "remove" => match serde_json::from_str::<PodmanRemoveEvent>(&line) {
                    //     Ok(event) => {
                    //         debug!("Parsed as: {}", format!("{event:?}").code_str());
                    //         trace!("Parsed as: {}", format!("{event:?}").code_str());
                    //         let name = String::from("unknown");
                    //         Some(DockerEvent {
                    //             r#type: event.r#type,
                    //             action: event.status,
                    //             actor: DockerEventActor {
                    //                 id: name.clone(),
                    //                 attributes: DockerEventActorAttributes { image: Some(name) },
                    //             },
                    //         })
                    //     }
                    //     Err(error) => {
                    //         debug!("Skipping due to: {error}");
                    //         trace!("Skipping due to: {error}");
                    //         None
                    //     }
                    // },
                    "pull" | "untag" => match serde_json::from_str::<PodmanPullEvent>(&line) {
                        Ok(event) => {
                            debug!("Parsed as: {}", format!("{event:?}").code_str());
                            trace!("Parsed as: {}", format!("{event:?}").code_str());
                            Some(Event {
                                r#type: event.r#type,
                                action: event.status,
                                actor: DockerEventActor {
                                    id: event.name.clone(),
                                    attributes: DockerEventActorAttributes {
                                        image: Some(event.name),
                                    },
                                },
                                id: event.id,
                            })
                        }
                        Err(error) => {
                            debug!("Skipping due to: {error}");
                            trace!("Skipping due to: {error}");
                            None
                        }
                    },
                    "start" | "died" => match serde_json::from_str::<PodmanRunEvent>(&line) {
                        Ok(event) => {
                            debug!("Parsed as: {}", format!("{event:?}").code_str());
                            trace!("Parsed as: {}", format!("{event:?}").code_str());
                            let id = self.image_id(&event.image).unwrap();
                            let mut action = event.status;
                            if action == String::from("died") {
                                action = String::from("die");
                            }
                            Some(Event {
                                r#type: event.r#type,
                                action: action,
                                actor: DockerEventActor {
                                    id: id.clone(),
                                    attributes: DockerEventActorAttributes {
                                        image: Some(id.clone()),
                                    },
                                },
                                id: id.clone(),
                            })
                        }
                        Err(error) => {
                            debug!("Skipping due to: {error}");
                            trace!("Skipping due to: {error}");
                            None
                        }
                    },
                    "build" => match serde_json::from_str::<PodmanCreateEvent>(&line) {
                        Ok(event) => {
                            debug!("Parsed as: {}", format!("{event:?}").code_str());
                            trace!("Parsed as: {}", format!("{event:?}").code_str());
                            Some(Event {
                                r#type: event.r#type,
                                action: String::from("create"),
                                actor: DockerEventActor {
                                    id: event.name.clone(),
                                    attributes: DockerEventActorAttributes {
                                        image: Some(event.name.clone()),
                                    },
                                },
                                id: event.name,
                            })
                        }
                        Err(error) => {
                            debug!("Skipping due to: {error}");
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
                    debug!("Skipping due to: {error}");
                    trace!("Skipping due to: {error}");
                    None
                }
            }
        }))
    }

    // Ask Docker for the ID of an image.
    fn image_id(&self, image: &str) -> io::Result<String> {
        // Query Docker for the image ID.
        let output = run_command!("podman", "image", "inspect", "--format", "{{.ID}}", image)?;

        // Ensure the command succeeded.
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "Unable to determine ID of image {}.",
                image.code_str(),
            )));
        }

        // Interpret the output bytes as UTF-8 and trim any leading/trailing whitespace.
        String::from_utf8(output.stdout)
            .map(|output| output.trim().to_owned())
            .map_err(io::Error::other)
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

// A Docker event (a line of output from `docker system events --format '{{json .}}'`)
#[derive(Deserialize, Serialize, Debug)]
pub struct PodmanPullEvent {
    #[serde(rename = "Type")]
    r#type: String,

    #[serde(rename = "Status")]
    status: String,

    #[serde(rename = "ID")]
    id: String,

    #[serde(rename = "Name")]
    name: String,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct PodmanRunEvent {
    #[serde(rename = "Type")]
    r#type: String,

    #[serde(rename = "Status")]
    status: String,

    #[serde(rename = "Image")]
    image: String,
}

// A Docker event (a line of output from `docker system events --format '{{json .}}'`)
#[derive(Deserialize, Serialize, Debug)]
pub struct PodmanCreateEvent {
    #[serde(rename = "Type")]
    r#type: String,

    #[serde(rename = "Name")]
    name: String,
}

#[derive(Debug)]
pub struct Event {
    r#type: String,

    action: String,

    actor: DockerEventActor,

    id: String,
}

// A Docker event (a line of output from `docker system events --format '{{json .}}'`)
// #[derive(Deserialize, Serialize, Debug)]
// pub struct PodmanRemoveEvent {
//     #[serde(rename = "Type")]
//     r#type: String,

//     #[serde(rename = "Status")]
//     status: String,

//     #[serde(rename = "ID")]
//     id: String,
// }

// A line of output from `docker system df --format '{{json .}}'`
#[derive(Deserialize, Serialize, Debug)]
struct SpaceRecord {
    #[serde(rename = "Type")]
    r#type: String,

    #[serde(rename = "Size")]
    size: String,
}

// Each image may be associated with multiple of these repository-tag pairs. Docker will always
// report at least one repository-tag pair for each image. For untagged images, `tag` will be
// `<none>`, and `repository` may also take on that value [tag:at_least_one_repository_tag].
#[derive(Clone, Debug, Eq, PartialEq)]
struct RepositoryTag {
    repository: String,
    tag: String,
}

// This is the information Docker reports about each image when listing images. Note that the image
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

// A cache from image references to image IDs, which avoids querying Docker for every event
struct ImageIdCache {
    // Map from image reference to image ID and the time at which it was resolved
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
        image: &str,
        now: Instant,
        resolve: impl FnOnce(&str) -> io::Result<String>,
    ) -> io::Result<String> {
        // Use the cached ID if it's fresh enough.
        if let Some((image_id, resolved_at)) = self.entries.get(image)
            && now.duration_since(*resolved_at) < IMAGE_ID_CACHE_TTL
        {
            trace!(
                "Using cached ID {} for image {}.",
                image_id.code_str(),
                image.code_str(),
            );
            return Ok(image_id.clone());
        }

        // Evict stale entries so the cache doesn't grow without bound.
        self.entries
            .retain(|_, (_, resolved_at)| now.duration_since(*resolved_at) < IMAGE_ID_CACHE_TTL);

        // Resolve the ID and remember it.
        let image_id = resolve(image)?;
        self.entries
            .insert(image.to_owned(), (image_id.clone(), now));
        Ok(image_id)
    }

    // Forget all cached IDs.
    fn clear(&mut self) {
        self.entries.clear();
    }
}
// Determine Docker's root directory.
#[cfg(target_os = "linux")]
fn docker_root_dir() -> io::Result<PathBuf> {
    let output = run_command!("docker", "system", "--format", "{{.DockerRootDir}}")?;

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

// Find size of filesystem on which docker root directory is stored.
#[cfg(target_os = "linux")]
fn docker_root_dir_filesystem_size() -> io::Result<Byte> {
    let root_dir = docker_root_dir()?;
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
    if let Some(image) = state.images.get(image_id)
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
        image_id.to_owned(),
        state::Image {
            parent_id: engine.parent_id(state, image_id)?,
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
    // Chrono can't read the "EST", so remove it before parsing.
    let timestamp_without_timezone_triad = timestamp
        .trim()
        .rsplitn(2, ' ')
        .last()
        .ok_or_else(|| io::Error::other("Failed to remove timezone string."))?;

    // Parse the date and convert it into a duration since the UNIX epoch.
    let duration =
        match DateTime::parse_from_str(timestamp_without_timezone_triad, "%Y-%m-%d %H:%M:%S %z") {
            Ok(datetime) => datetime.signed_duration_since(DateTime::<Utc>::UNIX_EPOCH),
            Err(error) => return Err(io::Error::other(error)),
        };

    // Convert the duration into a `std::time::Duration`. If the duration is negative, it will be
    // clamped to zero. This can occur when building images with `kaniko --reproducible`, as the
    // resulting images have `0001-01-01 00:00:00 +0000 UTC` for their creation timestamp.
    Ok(duration.to_std().unwrap_or(Duration::ZERO))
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
        match (SystemTime::now() - duration).duration_since(UNIX_EPOCH) {
            Ok(time_stamp) => {
                sorted_image_nodes.retain(|(image_id, image_node)| {
                    if image_node.last_used_since_epoch > time_stamp {
                        debug!(
                            "Ignored image {} due to the {} flag.",
                            image_id.code_str(),
                            "--min-age".code_str(),
                        );

                        return false;
                    }

                    true
                });
            }
            Err(e) => return Err(io::Error::new(io::ErrorKind::InvalidInput, e)),
        }
    }

    // Check if we're over the threshold.
    let mut deleted_image_ids = HashSet::new();
    let space = engine.space_usage()?;
    if space > threshold {
        info!(
            "Docker images are currently using {}, but the limit is {}.",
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
            for (image_id, _) in image_ids {
                // Delete the image.
                if let Err(error) = engine.delete_image(image_id) {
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

// Stream Docker events and vacuum when necessary.
#[expect(clippy::too_many_lines, clippy::type_complexity)]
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
            Byte::from_u128((p * docker_root_dir_filesystem_size()?.as_u128() as f64) as u128)
                .unwrap()
        }
    };

    // NOTE: Don't change this log line, since the test in the Homebrew formula
    // (https://github.com/Homebrew/homebrew-core/blob/HEAD/Formula/d/docuum.rb) relies on it.
    info!("Performing an initial vacuum on startup\u{2026}");

    // Run the main vacuum logic.
    vacuum(
        state,
        *first_run,
        threshold,
        settings.keep.as_ref(),
        settings.deletion_chunk_size,
        settings.min_age,
        settings.engine.as_ref(),
    )?;
    state::save(state)?;
    *first_run = false;

    let mut image_id_cache = ImageIdCache::new();

    for event in settings.engine.read_events(destructors) {
        if event.action == "untag" {
            // since delete don't increase the image space usage we don't care about them
            info!("got untag event");
            info!("{:?}", settings.engine.space_usage());
            continue;
        }
        // Get the ID of the image.
        let image_reference = if event.r#type == "container" {
            event.id.clone()
        } else if event.r#type == "image" {
            event.actor.id
        } else {
            trace!("Skipping due to irrelevance.");
            continue;
        };
        let image_id_result = if event.r#type == "image" {
            // Image events can change what references point to, so they invalidate the cache.
            image_id_cache.clear();
            //settings.engine.image_id(&image_reference)
            Ok(event.id)
        } else {
            image_id_cache.get(&image_reference, Instant::now(), |_image| {
                // settings.engine.image_id(image)
                Ok(event.id)
            })
        };
        let image_id = match image_id_result {
            Ok(image_id) => image_id,
            Err(error) => {
                if event.r#type == "image" && matches!(event.action.as_str(), "delete" | "untag") {
                    trace!(
                        "Skipping {} event for {} because the image is already gone: {}",
                        event.action.code_str(),
                        image_reference.code_str(),
                        error.to_string().code_str(),
                    );
                    continue;
                }

                return Err(error);
            }
        };

        // Inform the user that we're handling an event.
        debug!("Waking up\u{2026}");

        // Update the timestamp for this image.
        let touch = touch_image(state, &image_id, true, settings.engine.as_ref())?;
        if touch == Touch::New {
            // Run the main vacuum logic only if a new image came in.
            vacuum(
                state,
                *first_run,
                threshold,
                settings.keep.as_ref(),
                settings.deletion_chunk_size,
                settings.min_age,
                settings.engine.as_ref(),
            )?;
        }

        // Persist the state, unless nothing changed.
        if touch != Touch::Unchanged {
            state::save(state)?;
        }

        // Inform the user that we're done for now.
        debug!("Going back to sleep\u{2026}");
    }

    // The `for` loop above will only terminate if something happened to `docker system events`.
    Err(io::Error::other(format!(
        "{} terminated.",
        "docker system events".code_str(),
    )))
}

// #[cfg(test)]
// mod tests {
//     use super::{
//         CONTAINER_STATUSES, IMAGE_ID_CACHE_TTL, ImageIdCache, ImageNode, ImageRecord,
//         LAST_USED_GRANULARITY, RepositoryTag, Touch, UNINSPECTABLE_CONTAINER_STATUSES,
//         construct_polyforest, parse_docker_date, touch_image,
//     };
//     use crate::{
//         run::Podman,
//         state::{self, State},
//     };
//     use std::{
//         collections::{HashMap, HashSet},
//         io,
//         time::{Duration, Instant, SystemTime, UNIX_EPOCH},
//     };

//     #[test]
//     fn uninspectable_container_statuses_are_container_statuses() {
//         assert!(
//             UNINSPECTABLE_CONTAINER_STATUSES
//                 .iter()
//                 .all(|status| CONTAINER_STATUSES.contains(status)),
//         );
//     }

//     // Resolve any image to a fixed ID, for testing `ImageIdCache`.
//     fn resolve_to(image_id: &str) -> impl FnOnce(&str) -> io::Result<String> {
//         move |_| Ok(image_id.to_owned())
//     }

//     #[test]
//     fn image_id_cache_hit() -> io::Result<()> {
//         let mut cache = ImageIdCache::new();
//         let now = Instant::now();

//         assert_eq!(cache.get("alpine", now, resolve_to("id-0"))?, "id-0");
//         assert_eq!(
//             cache.get("alpine", now + IMAGE_ID_CACHE_TTL / 2, |_| {
//                 panic!("The cached ID should have been used.")
//             })?,
//             "id-0",
//         );

//         Ok(())
//     }

//     #[test]
//     fn image_id_cache_expiry() -> io::Result<()> {
//         let mut cache = ImageIdCache::new();
//         let now = Instant::now();

//         assert_eq!(cache.get("alpine", now, resolve_to("id-0"))?, "id-0");
//         assert_eq!(
//             cache.get("alpine", now + IMAGE_ID_CACHE_TTL, resolve_to("id-1"))?,
//             "id-1",
//         );

//         Ok(())
//     }

//     #[test]
//     fn image_id_cache_eviction() -> io::Result<()> {
//         let mut cache = ImageIdCache::new();
//         let now = Instant::now();

//         cache.get("alpine", now, resolve_to("id-0"))?;
//         cache.get("debian", now + IMAGE_ID_CACHE_TTL, resolve_to("id-1"))?;

//         assert_eq!(cache.entries.len(), 1);
//         assert!(cache.entries.contains_key("debian"));

//         Ok(())
//     }

//     #[test]
//     fn image_id_cache_clear() -> io::Result<()> {
//         let mut cache = ImageIdCache::new();
//         let now = Instant::now();

//         cache.get("alpine", now, resolve_to("id-0"))?;
//         cache.clear();

//         assert_eq!(cache.get("alpine", now, resolve_to("id-1"))?, "id-1");

//         Ok(())
//     }

//     #[test]
//     fn image_id_cache_error() {
//         let mut cache = ImageIdCache::new();
//         let now = Instant::now();

//         assert!(
//             cache
//                 .get("alpine", now, |_| Err(io::Error::other("No such image.")))
//                 .is_err(),
//         );
//         assert!(cache.entries.is_empty());
//     }

//     // Construct a state containing a single image with the given last-used timestamp.
//     fn state_with_image(image_id: &str, last_used_since_epoch: Duration) -> State {
//         let mut images = HashMap::new();
//         images.insert(
//             image_id.to_owned(),
//             state::Image {
//                 parent_id: None,
//                 last_used_since_epoch,
//             },
//         );
//         State { images }
//     }

//     #[test]
//     fn touch_image_recent() -> io::Result<()> {
//         let image_id = "sha256:fe6ac15c7fac4b9b3a4c7c6eba0b1c8e0e3d2b3a1b0c9d8e7f6a5b4c3d2e1f0a";
//         let last_used = SystemTime::now()
//             .duration_since(UNIX_EPOCH)
//             .map_err(io::Error::other)?;
//         let mut state = state_with_image(image_id, last_used);
//         let engine = Box::new(Podman::new());

//         assert_eq!(
//             touch_image(&mut state, image_id, false, engine.as_ref())?,
//             Touch::Unchanged
//         );
//         assert_eq!(state.images[image_id].last_used_since_epoch, last_used);

//         Ok(())
//     }

//     #[test]
//     fn touch_image_stale() -> io::Result<()> {
//         let image_id = "sha256:fe6ac15c7fac4b9b3a4c7c6eba0b1c8e0e3d2b3a1b0c9d8e7f6a5b4c3d2e1f0a";
//         let last_used = SystemTime::now()
//             .duration_since(UNIX_EPOCH)
//             .map_err(io::Error::other)?
//             .saturating_sub(LAST_USED_GRANULARITY);
//         let mut state = state_with_image(image_id, last_used);

//         assert_eq!(touch_image(&mut state, image_id, false)?, Touch::Updated);
//         assert!(state.images[image_id].last_used_since_epoch > last_used);

//         Ok(())
//     }

//     #[test]
//     fn touch_image_future() -> io::Result<()> {
//         let image_id = "sha256:fe6ac15c7fac4b9b3a4c7c6eba0b1c8e0e3d2b3a1b0c9d8e7f6a5b4c3d2e1f0a";
//         let last_used = SystemTime::now()
//             .duration_since(UNIX_EPOCH)
//             .map_err(io::Error::other)?
//             + Duration::from_hours(1);
//         let mut state = state_with_image(image_id, last_used);

//         assert_eq!(touch_image(&mut state, image_id, false)?, Touch::Updated);
//         assert!(state.images[image_id].last_used_since_epoch < last_used);

//         Ok(())
//     }

//     #[test]
//     fn parse_docker_date_valid() {
//         assert_eq!(
//             parse_docker_date("2022-02-25 12:53:30 -0800 PST").unwrap(),
//             Duration::from_secs(1_645_822_410),
//         );
//     }

//     #[test]
//     fn parse_docker_date_before_unix_epoch() {
//         assert_eq!(
//             parse_docker_date("0001-01-01 00:00:00 +0000 UTC").unwrap(),
//             Duration::ZERO,
//         );
//     }

//     #[test]
//     fn parse_docker_date_invalid() {
//         assert!(parse_docker_date("invalid").is_err());
//     }

//     #[test]
//     fn construct_polyforest_empty() -> io::Result<()> {
//         let state = State {
//             images: HashMap::new(),
//         };

//         let image_records = HashMap::new();
//         let image_ids_in_use = HashSet::new();
//         let image_graph = construct_polyforest(&state, true, &image_records, &image_ids_in_use)?;

//         assert_eq!(0, image_graph.len());

//         Ok(())
//     }

//     #[test]
//     fn construct_polyforest_single_image() -> io::Result<()> {
//         let image_id = "id-0";

//         let mut images = HashMap::new();
//         images.insert(
//             image_id.to_owned(),
//             state::Image {
//                 parent_id: None,
//                 last_used_since_epoch: Duration::from_secs(42),
//             },
//         );

//         let state = State { images };

//         let image_record = ImageRecord {
//             parent_id: None,
//             created_since_epoch: Duration::from_secs(100),
//             repository_tags: vec![RepositoryTag {
//                 repository: String::from("alpine"),
//                 tag: String::from("latest"),
//             }],
//         };

//         let mut image_records = HashMap::new();
//         image_records.insert(image_id.to_owned(), image_record.clone());
//         let image_ids_in_use = HashSet::new();
//         let image_graph = construct_polyforest(&state, true, &image_records, &image_ids_in_use)?;

//         assert_eq!(1, image_graph.len());

//         assert_eq!(
//             Some(&ImageNode {
//                 image_record,
//                 last_used_since_epoch: Duration::from_secs(42),
//                 ancestors: 0,
//             }),
//             image_graph.get(image_id),
//         );

//         Ok(())
//     }

//     #[test]
//     fn construct_polyforest_single_image_missing_state() -> io::Result<()> {
//         let image_id = "id-0";
//         let images = HashMap::new();
//         let state = State { images };

//         let image_record = ImageRecord {
//             parent_id: None,
//             created_since_epoch: Duration::from_secs(100),
//             repository_tags: vec![RepositoryTag {
//                 repository: String::from("alpine"),
//                 tag: String::from("latest"),
//             }],
//         };

//         let mut image_records = HashMap::new();
//         image_records.insert(image_id.to_owned(), image_record.clone());
//         let image_ids_in_use = HashSet::new();
//         let image_graph = construct_polyforest(&state, true, &image_records, &image_ids_in_use)?;

//         assert_eq!(1, image_graph.len());

//         assert_eq!(
//             Some(&ImageNode {
//                 image_record,
//                 last_used_since_epoch: Duration::from_secs(100),
//                 ancestors: 0,
//             }),
//             image_graph.get(image_id),
//         );

//         Ok(())
//     }

//     #[test]
//     fn construct_polyforest_parent_child_increasing_timestamps() -> io::Result<()> {
//         let image_id_0 = "id-0";
//         let image_id_1 = "id-1";

//         let mut images = HashMap::new();
//         images.insert(
//             image_id_0.to_owned(),
//             state::Image {
//                 parent_id: None,
//                 last_used_since_epoch: Duration::from_secs(42),
//             },
//         );
//         images.insert(
//             image_id_1.to_owned(),
//             state::Image {
//                 parent_id: Some(image_id_0.to_owned()),
//                 last_used_since_epoch: Duration::from_secs(43),
//             },
//         );

//         let state = State { images };

//         let image_record_0 = ImageRecord {
//             parent_id: None,
//             created_since_epoch: Duration::from_secs(100),
//             repository_tags: vec![RepositoryTag {
//                 repository: String::from("alpine"),
//                 tag: String::from("latest"),
//             }],
//         };

//         let image_record_1 = ImageRecord {
//             parent_id: Some(image_id_0.to_owned()),
//             created_since_epoch: Duration::from_secs(101),
//             repository_tags: vec![RepositoryTag {
//                 repository: String::from("debian"),
//                 tag: String::from("latest"),
//             }],
//         };

//         let mut image_records = HashMap::new();
//         image_records.insert(image_id_0.to_owned(), image_record_0.clone());
//         image_records.insert(image_id_1.to_owned(), image_record_1.clone());
//         let image_ids_in_use = HashSet::new();
//         let image_graph = construct_polyforest(&state, true, &image_records, &image_ids_in_use)?;

//         assert_eq!(2, image_graph.len());

//         assert_eq!(
//             Some(&ImageNode {
//                 image_record: image_record_0,
//                 last_used_since_epoch: Duration::from_secs(43),
//                 ancestors: 0,
//             }),
//             image_graph.get(image_id_0),
//         );

//         assert_eq!(
//             Some(&ImageNode {
//                 image_record: image_record_1,
//                 last_used_since_epoch: Duration::from_secs(43),
//                 ancestors: 1,
//             }),
//             image_graph.get(image_id_1),
//         );

//         Ok(())
//     }

//     #[test]
//     fn construct_polyforest_parent_child_decreasing_timestamps() -> io::Result<()> {
//         let image_id_0 = "id-0";
//         let image_id_1 = "id-1";

//         let mut images = HashMap::new();
//         images.insert(
//             image_id_0.to_owned(),
//             state::Image {
//                 parent_id: None,
//                 last_used_since_epoch: Duration::from_secs(43),
//             },
//         );
//         images.insert(
//             image_id_1.to_owned(),
//             state::Image {
//                 parent_id: Some(image_id_0.to_owned()),
//                 last_used_since_epoch: Duration::from_secs(42),
//             },
//         );

//         let state = State { images };

//         let image_record_0 = ImageRecord {
//             parent_id: None,
//             created_since_epoch: Duration::from_secs(100),
//             repository_tags: vec![RepositoryTag {
//                 repository: String::from("alpine"),
//                 tag: String::from("latest"),
//             }],
//         };

//         let image_record_1 = ImageRecord {
//             parent_id: Some(image_id_0.to_owned()),
//             created_since_epoch: Duration::from_secs(101),
//             repository_tags: vec![RepositoryTag {
//                 repository: String::from("debian"),
//                 tag: String::from("latest"),
//             }],
//         };

//         let mut image_records = HashMap::new();
//         image_records.insert(image_id_0.to_owned(), image_record_0.clone());
//         image_records.insert(image_id_1.to_owned(), image_record_1.clone());
//         let image_ids_in_use = HashSet::new();
//         let image_graph = construct_polyforest(&state, true, &image_records, &image_ids_in_use)?;

//         assert_eq!(2, image_graph.len());

//         assert_eq!(
//             Some(&ImageNode {
//                 image_record: image_record_0,
//                 last_used_since_epoch: Duration::from_secs(43),
//                 ancestors: 0,
//             }),
//             image_graph.get(image_id_0),
//         );

//         assert_eq!(
//             Some(&ImageNode {
//                 image_record: image_record_1,
//                 last_used_since_epoch: Duration::from_secs(42),
//                 ancestors: 1,
//             }),
//             image_graph.get(image_id_1),
//         );

//         Ok(())
//     }

//     #[test]
//     fn construct_polyforest_grandparent_parent_child_increasing_timestamps() -> io::Result<()> {
//         let image_id_0 = "id-0";
//         let image_id_1 = "id-1";
//         let image_id_2 = "id-2";

//         let mut images = HashMap::new();
//         images.insert(
//             image_id_0.to_owned(),
//             state::Image {
//                 parent_id: None,
//                 last_used_since_epoch: Duration::from_secs(42),
//             },
//         );
//         images.insert(
//             image_id_1.to_owned(),
//             state::Image {
//                 parent_id: Some(image_id_0.to_owned()),
//                 last_used_since_epoch: Duration::from_secs(43),
//             },
//         );
//         images.insert(
//             image_id_2.to_owned(),
//             state::Image {
//                 parent_id: Some(image_id_1.to_owned()),
//                 last_used_since_epoch: Duration::from_secs(44),
//             },
//         );

//         let state = State { images };

//         let image_record_0 = ImageRecord {
//             parent_id: None,
//             created_since_epoch: Duration::from_secs(100),
//             repository_tags: vec![RepositoryTag {
//                 repository: String::from("alpine"),
//                 tag: String::from("latest"),
//             }],
//         };

//         let image_record_1 = ImageRecord {
//             parent_id: Some(image_id_0.to_owned()),
//             created_since_epoch: Duration::from_secs(101),
//             repository_tags: vec![RepositoryTag {
//                 repository: String::from("debian"),
//                 tag: String::from("latest"),
//             }],
//         };

//         let image_record_2 = ImageRecord {
//             parent_id: Some(image_id_1.to_owned()),
//             created_since_epoch: Duration::from_secs(102),
//             repository_tags: vec![RepositoryTag {
//                 repository: String::from("ubuntu"),
//                 tag: String::from("latest"),
//             }],
//         };

//         let mut image_records = HashMap::new();
//         image_records.insert(image_id_0.to_owned(), image_record_0.clone());
//         image_records.insert(image_id_1.to_owned(), image_record_1.clone());
//         image_records.insert(image_id_2.to_owned(), image_record_2.clone());
//         let image_ids_in_use = HashSet::new();
//         let image_graph = construct_polyforest(&state, true, &image_records, &image_ids_in_use)?;

//         assert_eq!(3, image_graph.len());

//         assert_eq!(
//             Some(&ImageNode {
//                 image_record: image_record_0,
//                 last_used_since_epoch: Duration::from_secs(44),
//                 ancestors: 0,
//             }),
//             image_graph.get(image_id_0),
//         );

//         assert_eq!(
//             Some(&ImageNode {
//                 image_record: image_record_1,
//                 last_used_since_epoch: Duration::from_secs(44),
//                 ancestors: 1,
//             }),
//             image_graph.get(image_id_1),
//         );

//         assert_eq!(
//             Some(&ImageNode {
//                 image_record: image_record_2,
//                 last_used_since_epoch: Duration::from_secs(44),
//                 ancestors: 2,
//             }),
//             image_graph.get(image_id_2),
//         );

//         Ok(())
//     }

//     #[test]
//     fn construct_polyforest_grandparent_parent_child_decreasing_timestamps() -> io::Result<()> {
//         let image_id_0 = "id-0";
//         let image_id_1 = "id-1";
//         let image_id_2 = "id-2";

//         let mut images = HashMap::new();
//         images.insert(
//             image_id_0.to_owned(),
//             state::Image {
//                 parent_id: None,
//                 last_used_since_epoch: Duration::from_secs(44),
//             },
//         );
//         images.insert(
//             image_id_1.to_owned(),
//             state::Image {
//                 parent_id: Some(image_id_0.to_owned()),
//                 last_used_since_epoch: Duration::from_secs(43),
//             },
//         );
//         images.insert(
//             image_id_2.to_owned(),
//             state::Image {
//                 parent_id: Some(image_id_1.to_owned()),
//                 last_used_since_epoch: Duration::from_secs(42),
//             },
//         );

//         let state = State { images };

//         let image_record_0 = ImageRecord {
//             parent_id: None,
//             created_since_epoch: Duration::from_secs(100),
//             repository_tags: vec![RepositoryTag {
//                 repository: String::from("alpine"),
//                 tag: String::from("latest"),
//             }],
//         };

//         let image_record_1 = ImageRecord {
//             parent_id: Some(image_id_0.to_owned()),
//             created_since_epoch: Duration::from_secs(101),
//             repository_tags: vec![RepositoryTag {
//                 repository: String::from("debian"),
//                 tag: String::from("latest"),
//             }],
//         };

//         let image_record_2 = ImageRecord {
//             parent_id: Some(image_id_1.to_owned()),
//             created_since_epoch: Duration::from_secs(102),
//             repository_tags: vec![RepositoryTag {
//                 repository: String::from("ubuntu"),
//                 tag: String::from("latest"),
//             }],
//         };

//         let mut image_records = HashMap::new();
//         image_records.insert(image_id_0.to_owned(), image_record_0.clone());
//         image_records.insert(image_id_1.to_owned(), image_record_1.clone());
//         image_records.insert(image_id_2.to_owned(), image_record_2.clone());
//         let image_ids_in_use = HashSet::new();
//         let image_graph = construct_polyforest(&state, true, &image_records, &image_ids_in_use)?;

//         assert_eq!(3, image_graph.len());

//         assert_eq!(
//             Some(&ImageNode {
//                 image_record: image_record_0,
//                 last_used_since_epoch: Duration::from_secs(44),
//                 ancestors: 0,
//             }),
//             image_graph.get(image_id_0),
//         );

//         assert_eq!(
//             Some(&ImageNode {
//                 image_record: image_record_1,
//                 last_used_since_epoch: Duration::from_secs(43),
//                 ancestors: 1,
//             }),
//             image_graph.get(image_id_1),
//         );

//         assert_eq!(
//             Some(&ImageNode {
//                 image_record: image_record_2,
//                 last_used_since_epoch: Duration::from_secs(42),
//                 ancestors: 2,
//             }),
//             image_graph.get(image_id_2),
//         );

//         Ok(())
//     }

//     #[test]
//     fn construct_polyforest_multiple_children() -> io::Result<()> {
//         let image_id_0 = "id-0";
//         let image_id_1 = "id-1";
//         let image_id_2 = "id-2";

//         let mut images = HashMap::new();
//         images.insert(
//             image_id_0.to_owned(),
//             state::Image {
//                 parent_id: None,
//                 last_used_since_epoch: Duration::from_secs(43),
//             },
//         );
//         images.insert(
//             image_id_1.to_owned(),
//             state::Image {
//                 parent_id: Some(image_id_0.to_owned()),
//                 last_used_since_epoch: Duration::from_secs(42),
//             },
//         );
//         images.insert(
//             image_id_2.to_owned(),
//             state::Image {
//                 parent_id: Some(image_id_0.to_owned()),
//                 last_used_since_epoch: Duration::from_secs(44),
//             },
//         );

//         let state = State { images };

//         let image_record_0 = ImageRecord {
//             parent_id: None,
//             created_since_epoch: Duration::from_secs(100),
//             repository_tags: vec![RepositoryTag {
//                 repository: String::from("alpine"),
//                 tag: String::from("latest"),
//             }],
//         };

//         let image_record_1 = ImageRecord {
//             parent_id: Some(image_id_0.to_owned()),
//             created_since_epoch: Duration::from_secs(101),
//             repository_tags: vec![RepositoryTag {
//                 repository: String::from("debian"),
//                 tag: String::from("latest"),
//             }],
//         };

//         let image_record_2 = ImageRecord {
//             parent_id: Some(image_id_0.to_owned()),
//             created_since_epoch: Duration::from_secs(102),
//             repository_tags: vec![RepositoryTag {
//                 repository: String::from("ubuntu"),
//                 tag: String::from("latest"),
//             }],
//         };

//         let mut image_records = HashMap::new();
//         image_records.insert(image_id_0.to_owned(), image_record_0.clone());
//         image_records.insert(image_id_1.to_owned(), image_record_1.clone());
//         image_records.insert(image_id_2.to_owned(), image_record_2.clone());
//         let image_ids_in_use = HashSet::new();
//         let image_graph = construct_polyforest(&state, true, &image_records, &image_ids_in_use)?;

//         assert_eq!(3, image_graph.len());

//         assert_eq!(
//             Some(&ImageNode {
//                 image_record: image_record_0,
//                 last_used_since_epoch: Duration::from_secs(44),
//                 ancestors: 0,
//             }),
//             image_graph.get(image_id_0),
//         );

//         assert_eq!(
//             Some(&ImageNode {
//                 image_record: image_record_1,
//                 last_used_since_epoch: Duration::from_secs(42),
//                 ancestors: 1,
//             }),
//             image_graph.get(image_id_1),
//         );

//         assert_eq!(
//             Some(&ImageNode {
//                 image_record: image_record_2,
//                 last_used_since_epoch: Duration::from_secs(44),
//                 ancestors: 1,
//             }),
//             image_graph.get(image_id_2),
//         );

//         Ok(())
//     }
// }
