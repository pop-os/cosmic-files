use cosmic::iced::futures::channel::mpsc;
use cosmic::iced::futures::future::{BoxFuture, Fuse, FusedFuture};
use cosmic::iced::futures::stream::FuturesUnordered;
use cosmic::iced::futures::{self, FutureExt, SinkExt, StreamExt};
use cosmic::widget;
use image::{DynamicImage, ImageReader};
use mime_guess::mime;
use slab::Slab;
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::NamedTempFile;
use tokio::sync::{AcquireError, OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::JoinError;

use crate::format_size;
use crate::item::ItemMetadata;
use crate::large_image::{exceeds_memory_limit, should_use_tiling};
use crate::thumbnail_cacher::{CachedThumbnail, ThumbnailCacher, ThumbnailSize};
use crate::thumbnailer::{Thumbnailer, thumbnailer};

/// Maximum bytes of text to pass to the editor for preview; caps shaping work to avoid blocking.
/// Files larger than this get a truncated preview (first N bytes only).
const TEXT_PREVIEW_MAX_BYTES: usize = 256 * 1024; // 256 KiB
/// Maximum file size (bytes) to attempt text preview; files larger than this are skipped entirely.
const TEXT_PREVIEW_MAX_FILE_BYTES: u64 = 8 * 1000 * 1000; // 8 MiB

const EXTERNAL_THUMBNAILER_TIMEOUT: Duration = Duration::from_secs(30);
const EXTERNAL_THUMBNAILER_POLL: Duration = Duration::from_millis(20);

#[derive(Debug)]
pub enum ItemThumbnail {
    NotImage,
    Image(widget::image::Handle, Option<(u32, u32)>),
    Svg(widget::svg::Handle),
    Text(widget::text_editor::Content),
}

impl Clone for ItemThumbnail {
    fn clone(&self) -> Self {
        match self {
            Self::NotImage => Self::NotImage,
            Self::Image(handle, size_opt) => Self::Image(handle.clone(), *size_opt),
            Self::Svg(handle) => Self::Svg(handle.clone()),
            // Content cannot be cloned simply
            Self::Text(content) => {
                Self::Text(widget::text_editor::Content::with_text(&content.text()))
            }
        }
    }
}

#[derive(Clone)]
pub struct ThumbnailRequest {
    pub path: PathBuf,
    pub metadata: ItemMetadata,
    pub mime: mime::Mime,
    pub thumbnail_size: u32,
    pub max_mem: u64,
    pub jobs: usize,
    pub max_size_mb: u64,
}

enum ThumbnailStep {
    Done(ItemThumbnail),
    External(Box<ExternalThumbnail>),
}

struct ExternalThumbnail {
    path: PathBuf,
    metadata: ItemMetadata,
    mime: mime::Mime,
    thumbnail_size: u32,
    cacher: Option<ThumbnailCacher>,
    tried_supported_file: bool,
    thumbnailers: std::vec::IntoIter<Thumbnailer>,
}

fn check_size(path: &Path, size: u64, thumbnailer: &str, max_size: u64) -> bool {
    if size <= max_size {
        true
    } else {
        log::warn!(
            "skipping internal {} thumbnailer for {}: file size {} is larger than {}",
            thumbnailer,
            path.display(),
            format_size(size),
            format_size(max_size)
        );
        false
    }
}

impl ItemThumbnail {
    pub fn new(
        path: &Path,
        metadata: ItemMetadata,
        mime: mime::Mime,
        thumbnail_size: u32,
        max_mem: u64,
        jobs: usize,
        max_size_mb: u64,
    ) -> Self {
        let mut external = match Self::start(
            path,
            metadata,
            mime,
            thumbnail_size,
            max_mem,
            jobs,
            max_size_mb,
        ) {
            ThumbnailStep::Done(thumbnail) => return thumbnail,
            ThumbnailStep::External(external) => external,
        };

        while let Some((mut command, file, thumbnailer)) = external.next_command() {
            match command.status() {
                Ok(status) if status.success() => {
                    if let Some(thumbnail) = external.load(file) {
                        return thumbnail;
                    }
                }
                Ok(status) => external.failed(&thumbnailer, status),
                Err(err) => {
                    log::warn!(
                        "failed to run {thumbnailer:?} for {}: {}",
                        path.display(),
                        err
                    );
                }
            }
        }

        external.finish()
    }

    fn start(
        path: &Path,
        metadata: ItemMetadata,
        mime: mime::Mime,
        mut thumbnail_size: u32,
        max_mem: u64,
        jobs: usize,
        max_size_mb: u64,
    ) -> ThumbnailStep {
        let thumbnail_cacher =
            ThumbnailCacher::new(path, ThumbnailSize::from_pixel_size(thumbnail_size));
        match thumbnail_cacher.as_ref() {
            Ok(cache) => match cache.get_cached_thumbnail() {
                CachedThumbnail::Valid((thumbnail_path, size)) => {
                    // Check original image dimensions even when loading cached thumbnail
                    // This prevents trying to load huge images in preview mode
                    let original_dims = match image::image_dimensions(path) {
                        Ok((width, height)) => Some((width, height)),
                        Err(_) => size.map(|s| (s.pixel_size(), s.pixel_size())),
                    };

                    return ThumbnailStep::Done(Self::Image(
                        widget::image::Handle::from_path(thumbnail_path),
                        original_dims,
                    ));
                }
                CachedThumbnail::Failed => {
                    if mime.type_() != mime::IMAGE {
                        return ThumbnailStep::Done(Self::NotImage);
                    }
                }
                CachedThumbnail::RequiresUpdate(size) => {
                    thumbnail_size = size.pixel_size();
                }
            },
            Err(err) => {
                log::warn!(
                    "failed to create ThumbnailCache for {}: {}",
                    path.display(),
                    err
                );
            }
        }

        let size = metadata.file_size().unwrap_or_default();

        let mut tried_supported_file = false;
        // First try built-in image thumbnailer
        if mime.type_() == mime::IMAGE && check_size(path, size, "image", max_size_mb * 1000 * 1000)
        {
            // Check if image dimensions would exceed available memory budget
            // The GPU tiling system can handle large images, but we still need to decode them first
            let dimensions_ok = match image::image_dimensions(path) {
                Ok((width, height)) => {
                    if exceeds_memory_limit(width, height, max_mem) {
                        log::warn!(
                            "skipping thumbnail generation for {}: {}x{} image would exceed {}MB memory budget",
                            path.display(),
                            width,
                            height,
                            max_mem
                        );
                        false
                    } else {
                        if should_use_tiling(width, height) {
                            log::info!(
                                "Large image {}x{} detected, will use GPU tiling for display",
                                width,
                                height
                            );
                        }
                        true
                    }
                }
                Err(err) => {
                    log::debug!(
                        "failed to read dimensions for {}: {}, will try decoding",
                        path.display(),
                        err
                    );
                    true // If we can't read dimensions, try anyway
                }
            };

            if !dimensions_ok {
                // Skip this image entirely since it is too large to safely decode
                return ThumbnailStep::Done(Self::NotImage);
            }

            tried_supported_file = true;
            let dyn_img = match image::ImageReader::open(path)
                .and_then(image::ImageReader::with_guessed_format)
            {
                Ok(mut reader) => {
                    let mut limits = image::Limits::default();
                    let max_ram = max_mem * 1000 * 1000 / jobs as u64;
                    limits.max_alloc = Some(max_ram);
                    reader.limits(limits);
                    match reader.decode() {
                        Ok(reader) => Some(reader),
                        Err(err) => {
                            log::warn!("failed to decode {}: {}", path.display(), err);
                            None
                        }
                    }
                }
                Err(err) => {
                    log::warn!("failed to read {}: {}", path.display(), err);
                    None
                }
            };

            if let Some(dyn_img) = dyn_img {
                let (img_width, img_height) = (dyn_img.width(), dyn_img.height());

                if let Ok(cacher) = thumbnail_cacher.as_ref() {
                    match cacher.update_with_image(dyn_img) {
                        Ok(thumb_path) => {
                            return ThumbnailStep::Done(Self::Image(
                                widget::image::Handle::from_path(thumb_path),
                                Some((img_width, img_height)),
                            ));
                        }
                        Err(err) => {
                            log::warn!("cacher failed to decode {}: {}", path.display(), err);
                        }
                    }
                } else {
                    // Fallback for when thumbnail cacher isn't available.
                    let thumbnail = dyn_img
                        .thumbnail(thumbnail_size, thumbnail_size)
                        .into_rgba8();
                    return ThumbnailStep::Done(Self::Image(
                        widget::image::Handle::from_rgba(
                            thumbnail.width(),
                            thumbnail.height(),
                            thumbnail.into_raw(),
                        ),
                        Some((img_width, img_height)),
                    ));
                }
            }
        }

        let thumbnailers = thumbnailer(&mime);
        let external = ExternalThumbnail {
            path: path.to_path_buf(),
            metadata,
            mime,
            thumbnail_size,
            cacher: thumbnail_cacher.ok(),
            tried_supported_file: tried_supported_file || !thumbnailers.is_empty(),
            thumbnailers: thumbnailers.into_iter(),
        };

        if external.thumbnailers.as_slice().is_empty() {
            ThumbnailStep::Done(external.finish())
        } else {
            ThumbnailStep::External(Box::new(external))
        }
    }
}

impl ExternalThumbnail {
    fn next_command(&mut self) -> Option<(Command, NamedTempFile, Thumbnailer)> {
        for thumbnailer in self.thumbnailers.by_ref() {
            let is_evince = thumbnailer.exec.starts_with("evince-thumbnailer ");
            let prefix = if is_evince {
                //TODO: apparmor config for evince-thumbnailer does not allow /tmp/cosmic-files*
                "gnome-desktop-"
            } else {
                "cosmic-files-"
            };

            // It's preferable to create the tempfile in the same directory as the final cached
            // thumbnail to ensure that no copies across filesytems need to be made. However,
            // the apparmor config for evince-thumbnailer does not allow this, so we need to
            // fallback to the system tempdir.
            let dir = if is_evince {
                None
            } else {
                self.cacher.as_ref().map(ThumbnailCacher::thumbnail_dir)
            };
            let file = match dir {
                Some(d) => tempfile::Builder::new().prefix(prefix).tempfile_in(d),
                None => tempfile::Builder::new().prefix(prefix).tempfile(),
            };
            let file = match file {
                Ok(ok) => ok,
                Err(err) => {
                    log::warn!(
                        "failed to create temporary file for thumbnail of {}: {}",
                        self.path.display(),
                        err
                    );
                    continue;
                }
            };

            let Some(command) = thumbnailer.command(&self.path, file.path(), self.thumbnail_size)
            else {
                continue;
            };
            return Some((command, file, thumbnailer));
        }

        None
    }

    fn failed(&self, thumbnailer: &Thumbnailer, status: ExitStatus) {
        log::warn!(
            "failed to run {:?} for {}: {}",
            thumbnailer,
            self.path.display(),
            status
        );
    }

    fn load(&self, file: NamedTempFile) -> Option<ItemThumbnail> {
        let image = match ImageReader::open(file.path()).and_then(ImageReader::with_guessed_format)
        {
            Ok(reader) => match reader.decode().map(DynamicImage::into_rgba8) {
                Ok(image) => image,
                Err(err) => {
                    log::warn!("failed to decode {}: {}", self.path.display(), err);
                    return None;
                }
            },
            Err(err) => {
                log::warn!("failed to read {}: {}", self.path.display(), err);
                return None;
            }
        };

        if let Some(cache) = &self.cacher
            && let Err(err) = cache.update_with_temp_file(file)
        {
            log::warn!(
                "failed to update cache for {}: {}",
                self.path.display(),
                err
            );
        }

        Some(ItemThumbnail::Image(
            widget::image::Handle::from_rgba(image.width(), image.height(), image.into_raw()),
            None,
        ))
    }

    fn finish(self) -> ItemThumbnail {
        let path = &self.path;
        let size = self.metadata.file_size().unwrap_or_default();
        let mut tried_supported_file = self.tried_supported_file;

        // Try internal thumbnailers that don't get cached.
        //TODO: adjust limits for internal thumbnailers as desired
        if self.mime.type_() == mime::IMAGE
            && self.mime.subtype() == mime::SVG
            && check_size(path, size, "svg", 8 * 1000 * 1000)
        {
            tried_supported_file = true;
            // Try built-in svg thumbnailer
            match fs::read(path) {
                Ok(data) => {
                    //TODO: validate SVG data
                    return ItemThumbnail::Svg(widget::svg::Handle::from_memory(data));
                }
                Err(err) => {
                    log::warn!("failed to read {}: {}", path.display(), err);
                }
            }
        } else if self.mime.type_() == mime::TEXT
            && check_size(path, size, "text", TEXT_PREVIEW_MAX_FILE_BYTES)
        {
            tried_supported_file = true;
            if size > 0 {
                // Reuse size from metadata above; cap allocation and read
                let read_cap = (size.min(TEXT_PREVIEW_MAX_BYTES as u64)) as usize;
                let mut buf = vec![0u8; read_cap];
                match File::open(path).and_then(|f| {
                    let n = Read::read(&mut f.take(read_cap as u64), &mut buf)?;
                    buf.truncate(n);
                    Ok(())
                }) {
                    Ok(()) => {
                        let text = match std::str::from_utf8(&buf) {
                            Ok(s) => s.to_string(),
                            Err(e) => {
                                // Use only the valid UTF-8 prefix (slice is guaranteed valid by valid_up_to())
                                std::str::from_utf8(&buf[..e.valid_up_to()])
                                    .unwrap_or("")
                                    .to_string()
                            }
                        };
                        if !text.is_empty() {
                            return ItemThumbnail::Text(widget::text_editor::Content::with_text(
                                &text,
                            ));
                        }
                    }
                    Err(err) => {
                        log::warn!("failed to read {}: {}", path.display(), err);
                    }
                }
            }
            // size == 0: empty file or unknown size; skip read and allocation
        }

        // If we weren't able to create a thumbnail, but we should have
        // been able to, create a fail marker so that it isn't tried the
        // next time.
        if let Some(cacher) = &self.cacher
            && tried_supported_file
            && let Err(err) = cacher.create_fail_marker()
        {
            log::warn!(
                "failed to create thumbnail fail marker for {}: {}",
                path.display(),
                err
            );
        }

        ItemThumbnail::NotImage
    }
}

struct ExternalChild {
    child: tokio::process::Child,
    file: NamedTempFile,
    thumbnailer: Thumbnailer,
    deadline: Instant,
    external: Box<ExternalThumbnail>,
}

struct Job {
    path: PathBuf,
    started: Instant,
    permit: Option<OwnedSemaphorePermit>,
    child: Option<ExternalChild>,
}

type Stage = BoxFuture<
    'static,
    (
        usize,
        Result<(Option<OwnedSemaphorePermit>, ThumbnailStep), JoinError>,
    ),
>;

enum Event {
    Requests(bool),
    Permit(Result<OwnedSemaphorePermit, AcquireError>),
    Stage(
        usize,
        Result<(Option<OwnedSemaphorePermit>, ThumbnailStep), JoinError>,
    ),
    Poll,
    Writing,
}

fn run_blocking(
    key: usize,
    permit: Option<OwnedSemaphorePermit>,
    f: impl FnOnce() -> ThumbnailStep + Send + 'static,
) -> Stage {
    tokio::task::spawn_blocking(move || (permit, f()))
        .map(move |result| (key, result))
        .boxed()
}

fn spawn_external(
    mut external: Box<ExternalThumbnail>,
) -> Result<ExternalChild, Box<ExternalThumbnail>> {
    while let Some((command, file, thumbnailer)) = external.next_command() {
        match tokio::process::Command::from(command)
            .kill_on_drop(true)
            .spawn()
        {
            Ok(child) => {
                return Ok(ExternalChild {
                    child,
                    file,
                    thumbnailer,
                    deadline: Instant::now() + EXTERNAL_THUMBNAILER_TIMEOUT,
                    external,
                });
            }
            Err(err) => {
                log::warn!(
                    "failed to run {thumbnailer:?} for {}: {}",
                    external.path.display(),
                    err
                );
            }
        }
    }

    Err(external)
}

fn next_external(
    key: usize,
    job: &mut Job,
    external: Box<ExternalThumbnail>,
    stages: &mut FuturesUnordered<Stage>,
) {
    match spawn_external(external) {
        Ok(child) => job.child = Some(child),
        Err(external) => stages.push(run_blocking(key, job.permit.take(), move || {
            ThumbnailStep::Done(external.finish())
        })),
    }
}

fn poll_children(running: &mut Slab<Job>, stages: &mut FuturesUnordered<Stage>) {
    let now = Instant::now();
    for (key, job) in running.iter_mut() {
        let Some(external_child) = job.child.as_mut() else {
            continue;
        };
        let exited = match external_child.child.try_wait() {
            Ok(Some(status)) => Ok(status),
            Ok(None) if now < external_child.deadline => continue,
            Ok(None) => Err(None),
            Err(err) => Err(Some(err)),
        };

        let Some(ExternalChild {
            file,
            thumbnailer,
            external,
            ..
        }) = job.child.take()
        else {
            continue;
        };
        match exited {
            Ok(status) if status.success() => {
                stages.push(run_blocking(
                    key,
                    job.permit.take(),
                    move || match external.load(file) {
                        Some(thumbnail) => ThumbnailStep::Done(thumbnail),
                        None => ThumbnailStep::External(external),
                    },
                ));
                continue;
            }
            Ok(status) => external.failed(&thumbnailer, status),
            Err(Some(err)) => {
                log::warn!(
                    "failed to run {thumbnailer:?} for {}: {}",
                    external.path.display(),
                    err
                );
            }
            Err(None) => {
                log::warn!(
                    "{thumbnailer:?} for {} did not finish in {:?}, killed it",
                    external.path.display(),
                    EXTERNAL_THUMBNAILER_TIMEOUT
                );
            }
        }
        next_external(key, job, external, stages);
    }
}

pub async fn generate_thumbnails(
    semaphore: Arc<Semaphore>,
    jobs: usize,
    mut requests: watch::Receiver<Vec<ThumbnailRequest>>,
    mut output: mpsc::Sender<(PathBuf, ItemThumbnail)>,
) {
    let mut queue = VecDeque::new();
    let mut running: Slab<Job> = Slab::new();
    let mut stages = FuturesUnordered::<Stage>::new();
    let mut acquire = Fuse::terminated();
    let mut next_poll = Instant::now();
    let mut refresh = true;

    loop {
        if refresh {
            refresh = false;
            queue = requests
                .borrow_and_update()
                .iter()
                .filter(|request| !running.iter().any(|(_, job)| job.path == request.path))
                .cloned()
                .collect::<VecDeque<_>>();
        }

        let children = running.iter().any(|(_, job)| job.child.is_some());
        if children && Instant::now() >= next_poll {
            poll_children(&mut running, &mut stages);
            next_poll = Instant::now() + EXTERNAL_THUMBNAILER_POLL;
        }

        let startable = queue
            .iter()
            .any(|request| !crate::operation::is_actively_writing_to(&request.path));
        if startable && running.len() < jobs && acquire.is_terminated() {
            acquire = semaphore.clone().acquire_owned().boxed().fuse();
        }
        let mut writing = if !startable && !queue.is_empty() {
            crate::operation::actively_writing_tick().boxed().fuse()
        } else {
            Fuse::terminated()
        };
        let mut poll = if running.iter().any(|(_, job)| job.child.is_some()) {
            tokio::time::sleep_until(next_poll.into()).boxed().fuse()
        } else {
            Fuse::terminated()
        };

        let event = futures::select! {
            changed = requests.changed().fuse() => Event::Requests(changed.is_ok()),
            permit = acquire => Event::Permit(permit),
            (key, result) = stages.select_next_some() => Event::Stage(key, result),
            () = poll => Event::Poll,
            () = writing => Event::Writing,
        };

        match event {
            Event::Requests(open) => {
                if !open {
                    return;
                }
                refresh = true;
            }
            Event::Permit(Ok(permit)) => {
                if running.len() >= jobs {
                    continue;
                }
                let Some(index) = queue
                    .iter()
                    .position(|request| !crate::operation::is_actively_writing_to(&request.path))
                else {
                    continue;
                };
                let Some(request) = queue.remove(index) else {
                    continue;
                };
                let key = running.insert(Job {
                    path: request.path.clone(),
                    started: Instant::now(),
                    permit: None,
                    child: None,
                });
                stages.push(run_blocking(key, Some(permit), move || {
                    ItemThumbnail::start(
                        &request.path,
                        request.metadata,
                        request.mime,
                        request.thumbnail_size,
                        request.max_mem,
                        request.jobs,
                        request.max_size_mb,
                    )
                }));
            }
            Event::Permit(Err(_)) => return,
            Event::Stage(key, Ok((permit, ThumbnailStep::External(external)))) => {
                let job = &mut running[key];
                job.permit = permit;
                next_external(key, job, external, &mut stages);
            }
            Event::Stage(key, Ok((_, ThumbnailStep::Done(thumbnail)))) => {
                let job = running.remove(key);
                log::debug!(
                    "thumbnailed {} in {:?}",
                    job.path.display(),
                    job.started.elapsed()
                );
                if output.send((job.path, thumbnail)).await.is_err() {
                    return;
                }
            }
            Event::Stage(key, Err(err)) => {
                let job = running.remove(key);
                log::warn!(
                    "failed to generate thumbnail for {}: {}",
                    job.path.display(),
                    err
                );
                if output
                    .send((job.path, ItemThumbnail::NotImage))
                    .await
                    .is_err()
                {
                    return;
                }
            }
            Event::Poll | Event::Writing => {}
        }
    }
}
