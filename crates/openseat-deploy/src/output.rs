//! Published outputs: where a run's tree is kept, which file a directory
//! path serves, what a space serves now, and what is deleted.
//!
//! A run leaves its tree in its own directory. The backend checks it and
//! hands it over; this module moves it to
//! `<data>/outputs/<space id>/<output id>/`, stores its record and, by the
//! rule of the pointer, makes it what the space serves. The proxy asks
//! [`OutputIndex`] on every request and gets its answer from memory.

use crate::util::{internal, io_error, remove_tree};
use crate::{Deployer, locked};
use openseat_store::model::{Millis, Output, Run, SpaceKind};
use openseat_store::repo::{Store, StoreError};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{OutputId, RunId, SpaceId};
use openseat_types::plan::is_plain_relative;
use openseat_types::ports::{OutputDir, OutputLocator, StaticContent};
use openseat_types::shared::files as shared_files;
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

/// What each job-kind space serves, in memory, for its default rendering
/// and for each of its variants. Cheap to clone; the clones share one
/// table.
#[derive(Clone, Default)]
pub struct OutputIndex {
    spaces: Arc<Mutex<HashMap<SpaceId, Served>>>,
}

/// What one space serves: the default's content, and each variant's by
/// name. A variant not listed is not served.
#[derive(Clone)]
pub(crate) struct Served {
    pub default: StaticContent,
    pub variants: HashMap<String, StaticContent>,
}

impl OutputIndex {
    pub(crate) fn set(&self, space: SpaceId, served: Served) {
        locked(&self.spaces).insert(space, served);
    }

    pub(crate) fn forget(&self, space: SpaceId) {
        locked(&self.spaces).remove(&space);
    }
}

impl OutputLocator for OutputIndex {
    fn current(&self, space: SpaceId, variant: &str) -> StaticContent {
        let spaces = locked(&self.spaces);
        let Some(served) = spaces.get(&space) else {
            return StaticContent::NotAJob;
        };
        if variant.is_empty() {
            return served.default.clone();
        }
        served
            .variants
            .get(variant)
            .cloned()
            .unwrap_or(StaticContent::NoSuchVariant)
    }
}

/// Why a tree that passed the hand-over check is still not published.
pub(crate) struct NotPublishable(pub String);

/// The file a directory path of the output serves.
///
/// The plan may name it. Otherwise it is `index.html` if the output has
/// one, or else the single HTML file at the top of the output. An output
/// with neither is refused: there would be nothing to show at the space's
/// address.
pub fn choose_index(
    dir: &Path,
    declared: Option<&str>,
) -> std::result::Result<String, NotPublishableReason> {
    let is_file =
        |name: &str| std::fs::symlink_metadata(dir.join(name)).is_ok_and(|meta| meta.is_file());
    if let Some(name) = declared {
        if !is_plain_relative(name) {
            return Err(NotPublishableReason(format!(
                "the index `{}` is not a path inside the output",
                name.escape_default()
            )));
        }
        if !is_file(name) {
            return Err(NotPublishableReason(format!(
                "the run did not write `{}`, which its content type names as the page to show",
                name.escape_default()
            )));
        }
        return Ok(name.to_owned());
    }
    if is_file("index.html") {
        return Ok("index.html".to_owned());
    }
    let mut pages: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
                .filter_map(|entry| entry.file_name().into_string().ok())
                .filter(|name| {
                    Path::new(name)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("html"))
                })
                .collect()
        })
        .unwrap_or_default();
    pages.sort();
    match pages.len() {
        1 => Ok(pages.remove(0)),
        0 => Err(NotPublishableReason(
            "the run wrote no HTML file at the top of its output directory; write \
             `index.html` there"
                .to_owned(),
        )),
        n => Err(NotPublishableReason(format!(
            "the output has {n} HTML files at its top and none is called `index.html`; \
             name the page to show `index.html`"
        ))),
    }
}

/// See [`choose_index`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotPublishableReason(pub String);

/// Counts the regular files of a tree and their bytes.
fn measure(path: &Path) -> (u64, u64) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return (0, 0);
    };
    if meta.is_file() {
        return (meta.len(), 1);
    }
    if !meta.is_dir() {
        return (0, 0);
    }
    std::fs::read_dir(path).map_or((0, 0), |entries| {
        entries.flatten().fold((0, 0), |(size, files), entry| {
            let (s, f) = measure(&entry.path());
            (size + s, files + f)
        })
    })
}

/// Whether something is at `path`, a link included. One guarded call;
/// a data directory that does not answer is an error, never "no".
async fn there(path: &Path) -> Result<bool> {
    match shared_files::symlink_metadata(path).await {
        Ok(_) => Ok(true),
        Err(e) if shared_files::is_stuck(&e) => Err(io_error("cannot look at an output", &e)),
        Err(_) => Ok(false),
    }
}

/// Whether `path` is a directory, as [`there`].
async fn is_dir(path: &Path) -> Result<bool> {
    match shared_files::metadata(path).await {
        Ok(meta) => Ok(meta.is_dir()),
        Err(e) if shared_files::is_stuck(&e) => Err(io_error("cannot look at an output", &e)),
        Err(_) => Ok(false),
    }
}

/// [`measure`] in a guarded thread.
async fn measured(path: &Path) -> Result<(u64, u64)> {
    let path = path.to_owned();
    shared_files::long(move || Ok(measure(&path)))
        .await
        .map_err(|e| io_error("cannot measure an output", &e))
}

/// Removes a tree in a guarded thread.
async fn remove_guarded(path: &Path) -> std::io::Result<()> {
    let path = path.to_owned();
    shared_files::long(move || remove_tree(&path)).await
}

impl<S: Store + 'static> Deployer<S> {
    /// What the proxy asks for a space's current output.
    pub fn outputs(&self) -> OutputIndex {
        self.inner.jobs.index.clone()
    }

    /// Reads from the database what a space serves and remembers it.
    ///
    /// One refresh at a time: without that, a refresh that read before a
    /// change could write after one that read after it, and the proxy
    /// would serve the older output until the next change.
    pub(crate) async fn refresh_output(&self, space: SpaceId) -> Result<()> {
        let inner = &self.inner;
        let _one_at_a_time = inner.jobs.refresh.lock().await;
        let Some(row) = inner.store.space(space).await? else {
            inner.jobs.index.forget(space);
            return Ok(());
        };
        if row.kind != SpaceKind::Job {
            inner.jobs.index.forget(space);
            return Ok(());
        }
        let content = |output: Option<Output>| match output {
            Some(output) => StaticContent::Output(OutputDir {
                path: inner.layout.output(space, output.id),
                index_file: output.index_file,
                generation: output.id.to_string(),
            }),
            None => StaticContent::NoOutput,
        };
        let default = content(inner.store.current_output(space, "").await?);
        // The variants in the settings; one whose values changed has no
        // current output, and shows that it has none yet (C30).
        let mut variants = HashMap::new();
        for name in row.settings.variants.keys() {
            let output = inner.store.current_output(space, name.as_str()).await?;
            variants.insert(name.as_str().to_owned(), content(output));
        }
        inner.jobs.index.set(space, Served { default, variants });
        Ok(())
    }

    /// Loads what every job-kind space serves. Called once at start.
    pub async fn load_outputs(&self) -> Result<()> {
        for space in self.inner.store.list_spaces().await? {
            if space.kind == SpaceKind::Job {
                self.refresh_output(space.id).await?;
            }
        }
        Ok(())
    }

    /// Moves a tree the backend accepted to its place among the space's
    /// outputs and stores its record. The output is not yet what the
    /// space serves.
    ///
    /// Safe to repeat: a tree that was moved already is found where it
    /// was moved to. A record the database refused leaves the tree in its
    /// place for the repeat (C157(2)).
    pub(crate) async fn store_output(
        &self,
        run: &Run,
        accepted: Option<(&Path, u64, u64)>,
        declared_index: Option<&str>,
    ) -> Result<std::result::Result<Output, NotPublishable>> {
        let inner = &self.inner;
        let id: OutputId = run
            .id
            .to_string()
            .parse()
            .map_err(|_| internal("a run id is not an output id"))?;
        let dest = inner.layout.output(run.space_id, id);
        let (size, files) = match accepted {
            Some((from, size, files)) => {
                if let Some(parent) = dest.parent() {
                    shared_files::create_dir_all(parent)
                        .await
                        .map_err(|e| io_error("cannot create the outputs directory", &e))?;
                }
                if !there(from).await? && is_dir(&dest).await? {
                    // An earlier attempt, cut off after the move, moved
                    // it already, and the backend still names the place
                    // it was taken from: the stored output is the one
                    // (R1). It is never removed for a source that is gone.
                    measured(&dest).await?
                } else {
                    if there(&dest).await? {
                        // Left by an attempt cut off during a copy, while
                        // the source is still there to be moved again.
                        remove_guarded(&dest)
                            .await
                            .map_err(|e| io_error("cannot replace a half-stored output", &e))?;
                    }
                    shared_files::rename(from, &dest)
                        .await
                        .map_err(|e| io_error("cannot move the output to its place", &e))?;
                    (size, files)
                }
            }
            // The backend no longer has the tree: an earlier attempt, cut
            // off, moved it already.
            None if is_dir(&dest).await? => measured(&dest).await?,
            None => {
                return Ok(Err(NotPublishable(
                    "the run left no output directory".to_owned(),
                )));
            }
        };
        let chosen = {
            let (dest, declared) = (dest.clone(), declared_index.map(str::to_owned));
            shared_files::call(move || Ok(choose_index(&dest, declared.as_deref())))
                .await
                .map_err(|e| io_error("cannot look at the output", &e))?
        };
        let index_file = match chosen {
            Ok(index) => index,
            Err(NotPublishableReason(reason)) => {
                let _ = remove_guarded(&dest).await;
                return Ok(Err(NotPublishable(reason)));
            }
        };
        let output = Output {
            id,
            created_at: self.now(),
            space_id: run.space_id,
            run_id: run.id,
            version_id: run.version_id,
            version_number: run.version_number,
            size: i64::try_from(size).unwrap_or(i64::MAX),
            file_count: i64::try_from(files).unwrap_or(i64::MAX),
            index_file,
            superseded_at: None,
            variant: run.variant.clone(),
        };
        // Written as the run's holder (stage 5, C124(4)): a Hub that no
        // longer holds the run records nothing. The tree stays in its
        // place; the sweep of outputs removes what no record names once
        // the run is over.
        match inner.store.insert_output_as(&output, &self.holder()).await {
            Ok(true) => Ok(Ok(output)),
            Ok(false) => Err(Error::new(
                ErrorCode::ConflictRevision,
                format!(
                    "the output of run `{}` was not recorded: this Hub does not hold the run \
                     any more",
                    run.id
                ),
            )),
            // Stored by the attempt that was cut off.
            Err(StoreError::Conflict) => match inner.store.output(id).await? {
                Some(stored) => Ok(Ok(stored)),
                None => Err(StoreError::Conflict.into()),
            },
            // An error of the database says nothing about the output
            // (C157(2)): the tree stays in its place. The repeat, by this
            // Hub or the next, finds it there and records it; what no
            // record ever names is removed by [`Deployer::sweep_outputs`].
            Err(e) => Err(e.into()),
        }
    }

    /// Makes an output what its space serves, if the rule of the pointer
    /// allows it: its version is still the active one and no later run
    /// has published; for a variant, also that the variant has the values
    /// the run used (C8). Returns whether it is current now.
    pub(crate) async fn publish(&self, output: &Output) -> Result<bool> {
        let inner = &self.inner;
        let mut tries = 0;
        let published = loop {
            // As the run's holder (C83): the output of a run that was
            // lost or moved is not made current by the member before.
            match inner
                .store
                .publish_output_as(output.id, &self.holder(), self.now())
                .await
            {
                Ok(published) => break published,
                // The outcome is unknown (C41): published if the space
                // now serves this output, or served it and a later one
                // superseded it; else tried again, up to
                // [`crate::util::REREADS`] times (C56(7)).
                Err(StoreError::Unavailable(why)) => {
                    tries += 1;
                    tokio::time::sleep(crate::util::AFTER_UNAVAILABLE).await;
                    match inner
                        .store
                        .current_output(output.space_id, &output.variant)
                        .await
                    {
                        Ok(Some(current)) if current.id == output.id => break true,
                        Ok(_) => {
                            if let Ok(Some(stored)) = inner.store.output(output.id).await
                                && stored.superseded_at.is_some()
                            {
                                break true;
                            }
                        }
                        Err(StoreError::Unavailable(_)) => {}
                        Err(e) => return Err(e.into()),
                    }
                    if tries >= crate::util::REREADS {
                        return Err(StoreError::Unavailable(why).into());
                    }
                }
                Err(e) => return Err(e.into()),
            }
        };
        if published {
            self.refresh_output(output.space_id).await?;
            let mut detail = json!({
                "output": output.id.to_string(),
                "run": output.run_id.to_string(),
                "version": output.version_number,
            });
            if !output.variant.is_empty() {
                detail["variant"] = json!(output.variant);
            }
            self.event("output.published", output.space_id, None, None, detail);
        }
        Ok(published)
    }

    /// Whether a version has a kept output of its default rendering.
    pub async fn has_kept_output(
        &self,
        space: SpaceId,
        version: openseat_types::id::VersionId,
    ) -> Result<bool> {
        Ok(self.kept_output_of(space, version).await?.is_some())
    }

    /// The most recent output of the default rendering of a version that is
    /// still kept.
    pub(crate) async fn kept_output_of(
        &self,
        space: SpaceId,
        version: openseat_types::id::VersionId,
    ) -> Result<Option<Output>> {
        let outputs = self.inner.store.list_outputs(space).await?;
        for output in outputs {
            if output.variant.is_empty()
                && output.version_id == version
                && is_dir(&self.inner.layout.output(space, output.id)).await?
            {
                return Ok(Some(output));
            }
        }
        Ok(None)
    }

    /// Deletes the outputs of a space that are no longer kept, and the
    /// records and logs of runs beyond `runs_kept`.
    ///
    /// The default rendering keeps `outputs_kept` outputs, and each variant
    /// two (C19), counted apart. The current output and the one before it
    /// are never deleted. Others go once they have not been current for
    /// the grace period. Returns how many outputs were deleted. What is
    /// kept of a variant that left the settings is counted the same way
    /// until its seven days are over.
    pub(crate) async fn prune_job(
        &self,
        space: SpaceId,
        outputs_kept: u32,
        runs_kept: u32,
        now: Millis,
    ) -> Result<u64> {
        let inner = &self.inner;
        // The records of a space this release does not run stay, and so do
        // the files they name.
        if self.left_to_newer(space).await? {
            return Ok(0);
        }
        let mut renderings: BTreeMap<String, Vec<Output>> = BTreeMap::new();
        let listed = inner.store.list_outputs(space).await?;
        let named: HashSet<OutputId> = listed.iter().map(|output| output.id).collect();
        for output in listed {
            renderings
                .entry(output.variant.clone())
                .or_default()
                .push(output);
        }
        let mut deleted = 0;
        for (variant, outputs) in &renderings {
            let kept = if variant.is_empty() {
                usize::try_from(outputs_kept).unwrap_or(usize::MAX)
            } else {
                VARIANT_OUTPUTS_KEPT
            };
            let current = inner
                .store
                .current_output(space, variant)
                .await?
                .map(|o| o.id);
            deleted += self
                .prune_outputs(space, outputs, current, kept, now)
                .await?;
        }
        for run in inner.store.prune_runs(space, runs_kept.max(1), now).await? {
            let _ =
                shared_files::remove_file(&openseat_exec::runs::run_log(&inner.layout, run)).await;
        }
        self.sweep_outputs(space, &named).await?;
        Ok(deleted)
    }

    /// Removes the output directories of a space that no record names
    /// (C157(2)): a tree moved into place whose record the database
    /// refused, of a run that then ended without it, or a directory whose
    /// removal failed after its record was deleted. `named` holds the ids
    /// the records named when they were read, before the directory is.
    /// A directory of a run that is not over is kept: its record may
    /// still be stored. One whose run is over is asked about once more,
    /// since its record may have been stored after `named` was read.
    /// A removal that fails is logged here and the sweep goes on with the
    /// next directory (C159(3)); the first such failure is the error
    /// answered once every directory was looked at, so the retention pass
    /// still reports it. The directories are taken in the order of their
    /// names. Returns how many were removed.
    pub(crate) async fn sweep_outputs(
        &self,
        space: SpaceId,
        named: &HashSet<OutputId>,
    ) -> Result<u64> {
        let inner = &self.inner;
        if self.left_to_newer(space).await? {
            return Ok(0);
        }
        let Ok(entries) = shared_files::names(&inner.layout.outputs(space)).await else {
            return Ok(0);
        };
        let mut ids: Vec<OutputId> = entries
            .iter()
            .filter_map(|(name, _)| name.to_str()?.parse().ok())
            .filter(|id| !named.contains(id))
            .collect();
        ids.sort_by_key(ToString::to_string);
        let mut removed = 0;
        let mut failed = None;
        for id in ids {
            let Ok(run) = id.to_string().parse::<RunId>() else {
                continue;
            };
            let over = inner
                .store
                .run(run)
                .await?
                .is_none_or(|row| row.state.is_terminal());
            if !over || inner.store.output(id).await?.is_some() {
                continue;
            }
            let dir = inner.layout.output(space, id);
            tracing::info!(%space, output = %id, "an output that no record names is removed");
            let gone = remove_guarded(&dir).await;
            match gone {
                Ok(()) => removed += 1,
                Err(e) => {
                    tracing::warn!(
                        %space,
                        output = %id,
                        "an output that no record names could not be removed; it is tried \
                         again at the next sweep: {e}"
                    );
                    failed.get_or_insert_with(|| {
                        io_error("cannot remove an output that no record names", &e)
                    });
                }
            }
        }
        match failed {
            Some(error) => Err(error),
            None => Ok(removed),
        }
    }

    /// Deletes the outputs of one rendering, newest first in `outputs`,
    /// beyond the `kept` newest, except `current` and the one current
    /// before it, once they have not been current for the grace period.
    async fn prune_outputs(
        &self,
        space: SpaceId,
        outputs: &[Output],
        current: Option<OutputId>,
        kept: usize,
        now: Millis,
    ) -> Result<u64> {
        let inner = &self.inner;
        let previous = outputs
            .iter()
            .filter(|o| o.superseded_at.is_some())
            .max_by_key(|o| (o.superseded_at, o.id))
            .map(|o| o.id);
        let grace =
            Millis::try_from(inner.config.runs.output_grace.as_millis()).unwrap_or(Millis::MAX);
        let mut deleted = 0;
        for output in outputs.iter().skip(kept.max(1)) {
            if Some(output.id) == current || Some(output.id) == previous {
                continue;
            }
            let since = output.superseded_at.unwrap_or(output.created_at);
            if since > now.saturating_sub(grace) {
                continue;
            }
            match inner.store.delete_output(output.id).await {
                Ok(()) => {}
                // It became current again just now.
                Err(StoreError::InUse) => continue,
                Err(e) => return Err(e.into()),
            }
            let dir = inner.layout.output(space, output.id);
            remove_guarded(&dir)
                .await
                .map_err(|e| io_error("cannot remove an output", &e))?;
            deleted += 1;
            let mut detail = json!({ "output": output.id.to_string() });
            if !output.variant.is_empty() {
                detail["variant"] = json!(output.variant);
            }
            self.event("output.deleted", space, None, None, detail);
        }
        Ok(deleted)
    }
}

/// How many outputs a variant keeps: the one it serves and the one before
/// (C19).
pub(crate) const VARIANT_OUTPUTS_KEPT: usize = 2;

/// The error code of an output that cannot be published.
pub(crate) const REFUSED: ErrorCode = ErrorCode::RunOutputRefused;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_index_is_the_named_file_or_index_html_or_the_only_page() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let reason = |r: std::result::Result<String, NotPublishableReason>| r.unwrap_err().0;
        assert!(reason(choose_index(dir, None)).contains("no HTML file"));
        std::fs::write(dir.join("report.html"), "x").unwrap();
        std::fs::write(dir.join("data.csv"), "x").unwrap();
        std::fs::create_dir(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/other.html"), "x").unwrap();
        assert_eq!(choose_index(dir, None).unwrap(), "report.html");
        std::fs::write(dir.join("second.HTML"), "x").unwrap();
        assert!(reason(choose_index(dir, None)).contains("2 HTML files"));
        std::fs::write(dir.join("index.html"), "x").unwrap();
        assert_eq!(choose_index(dir, None).unwrap(), "index.html");
        // A named index wins, and must be there and inside.
        assert_eq!(
            choose_index(dir, Some("sub/other.html")).unwrap(),
            "sub/other.html"
        );
        assert!(reason(choose_index(dir, Some("missing.html"))).contains("did not write"));
        assert!(reason(choose_index(dir, Some("../x.html"))).contains("not a path inside"));
        assert!(reason(choose_index(dir, Some("sub"))).contains("did not write"));
        // A link is never an index.
        std::os::unix::fs::symlink("/etc/passwd", dir.join("link.html")).unwrap();
        assert!(choose_index(dir, Some("link.html")).is_err());
    }
}
