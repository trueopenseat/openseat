//! What Rust builds keep for later ones (RS-22): the archives of crates, and a
//! `target/` directory for each person, space and toolchain. This module says
//! which build may use them, keeps them within `cache.max_size`, clears a
//! space's, and removes what builds and spaces that are gone left.
//!
//! The Hub removes only by its own path, which it derives from ids it knows,
//! and never while a build could take the directory: it is renamed away first.

use crate::util::{internal, remove_tree};
use crate::{Asked, DeployLog, Deployer};
use openseat_content::Origin;
use openseat_exec::env::crate_store::UNFINISHED;
use openseat_exec::env::rust_cargo::slot_generation;
use openseat_exec::env::{BuildCache, CacheScope, disk_is_low, noted_builds};
use openseat_store::model::{DeploymentState, EnvironmentKind, Millis, Space};
use openseat_store::repo::Store;
use openseat_types::api::caches::CacheCleared;
use openseat_types::config::CacheStrategy;
use openseat_types::error::Result;
use openseat_types::event::Event;
use openseat_types::id::{BuildId, SpaceId, UserId};
use openseat_types::paths::Layout;
use openseat_types::plan::EnvironmentPlan;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::fs::{DirBuilder, Metadata};
use std::io;
use std::net::IpAddr;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

/// How old the directory of a build must be before it counts as left behind,
/// besides that no build that runs has its name.
const LEFT_BEHIND: Duration = Duration::from_secs(60 * 60);

/// The same for an archive that was never finished, which nothing else names.
const NEVER_FINISHED: Duration = Duration::from_secs(24 * 60 * 60);

/// What [`prune_cargo_cache`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pruned {
    /// Kept `target` directories that were removed.
    pub slots: u64,
    /// Archives of crates that were removed.
    pub archives: u64,
    pub freed_bytes: u64,
    /// What is left for later builds.
    pub kept_bytes: u64,
    /// What was taken from the cache and could not be removed yet. It takes
    /// room too, and removing what is of use would not free it.
    pub stuck_bytes: u64,
    /// The spaces that had a directory larger than the limit by itself, and its
    /// size.
    pub too_large: Vec<(SpaceId, u64)>,
}

/// Something kept: where it is, when it was last used and what it takes.
struct Kept {
    path: PathBuf,
    space: Option<SpaceId>,
    used: (i64, i64),
    size: u64,
}

/// Removes slots, then archives, least recently used first, until the store is
/// within `max` bytes. A slot that is larger than `max` by itself goes first:
/// otherwise everything else would go before it. What an earlier removal left is
/// removed before anything else.
pub fn prune_cargo_cache(layout: &Layout, max: u64) -> io::Result<Pruned> {
    prune(layout, max, &|| false, &remove_twice)
}

/// [`prune_cargo_cache`], which goes on for as long as `short` says that the
/// disk is, and removes trees with `remove`.
fn prune(
    layout: &Layout,
    max: u64,
    short: &dyn Fn() -> bool,
    remove: &dyn Fn(&Path) -> io::Result<()>,
) -> io::Result<Pruned> {
    let mut failed = None;
    for path in names(&layout.cargo_removing())? {
        if let Err(e) = remove(&path) {
            failed = Some(e);
        }
    }
    let mut slots = Vec::new();
    for dir in names(&layout.cargo_all_targets())? {
        for path in names(&dir)? {
            slots.extend(kept_slot(path, parsed(&dir)));
        }
    }
    let mut archives = Vec::new();
    for path in names(&layout.cargo_archives())? {
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !is_unfinished(&path) {
            archives.push(Kept {
                space: None,
                // Set to now at each use.
                used: (meta.mtime(), meta.mtime_nsec()),
                size: on_disk(&meta),
                path,
            });
        }
    }
    slots.sort_by_key(|slot| (slot.size <= max, slot.used));
    archives.sort_by_key(|archive| archive.used);

    let mut pruned = Pruned {
        kept_bytes: slots.iter().chain(&archives).map(|kept| kept.size).sum(),
        ..Pruned::default()
    };
    let slots = slots.into_iter().map(|kept| (kept, true));
    let archives = archives.into_iter().map(|kept| (kept, false));
    // What is left of the slots that this pass took out.
    let mut left = 0;
    for (kept, slot) in slots.chain(archives) {
        if pruned.kept_bytes <= max && !short() {
            break;
        }
        let gone = if slot {
            set_aside(layout, &kept.path)
        } else {
            remove_tree(&kept.path).map(|()| None)
        };
        match gone {
            // It is no longer in the cache, whatever becomes of its files.
            Ok(Some(aside)) => {
                if let Err(e) = remove(&aside) {
                    failed = Some(e);
                    left += size_of(&aside);
                }
            }
            Ok(None) => {}
            Err(e) => {
                failed = Some(e);
                continue;
            }
        }
        pruned.kept_bytes -= kept.size;
        pruned.freed_bytes += kept.size;
        if slot {
            pruned.slots += 1;
            if let Some(space) = kept.space.filter(|_| kept.size > max && max > 0) {
                pruned.too_large.push((space, kept.size));
            }
        } else {
            pruned.archives += 1;
        }
    }
    for path in names(&layout.cargo_removing())? {
        pruned.stuck_bytes += size_of(&path);
    }
    pruned.freed_bytes = pruned.freed_bytes.saturating_sub(left);
    if let Some(e) = failed {
        tracing::warn!(
            stuck_bytes = pruned.stuck_bytes,
            "a part of the cache of Rust builds could not be removed: {e}; the next build or the \
             hourly clean-up tries again"
        );
    }
    Ok(pruned)
}

/// Removes every slot of a space. How many bytes they took.
fn clear_slots(layout: &Layout, space: SpaceId) -> io::Result<u64> {
    let dir = layout.cargo_targets(space);
    let freed = names(&dir)?
        .into_iter()
        .filter_map(|path| kept_slot(path, Some(space)))
        .map(|slot| slot.size)
        .sum();
    retire(layout, &dir)?;
    Ok(freed)
}

/// Removes a directory that a build may take at any time: a build finds the
/// whole of it or nothing. Succeeds when nothing is there.
fn retire(layout: &Layout, path: &Path) -> io::Result<()> {
    match set_aside(layout, path)? {
        Some(aside) => remove_twice(&aside),
        None => Ok(()),
    }
}

/// Takes a directory out of the cache. Where it is now, or `None` when nothing
/// was there.
fn set_aside(layout: &Layout, path: &Path) -> io::Result<Option<PathBuf>> {
    let away = layout.cargo_removing();
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&away)?;
    let away = away.join(BuildId::new().to_string());
    match std::fs::rename(path, &away) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        other => other.map(|()| Some(away)),
    }
}

/// Removes a tree into which the helper may just have moved one more slot, for
/// a build that had its space's directory open.
fn remove_twice(path: &Path) -> io::Result<()> {
    remove_tree(path).or_else(|_| remove_tree(path))
}

/// The entries of a directory, which may not be there.
fn names(dir: &Path) -> io::Result<Vec<PathBuf>> {
    match std::fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        other => other?.map(|entry| Ok(entry?.path())).collect(),
    }
}

fn parsed<T: std::str::FromStr>(path: &Path) -> Option<T> {
    path.file_name()?.to_str()?.parse().ok()
}

fn is_unfinished(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with(UNFINISHED))
}

fn on_disk(meta: &Metadata) -> u64 {
    meta.blocks().saturating_mul(512)
}

/// A slot and its size. `None` when a build took it meanwhile.
fn kept_slot(path: PathBuf, space: Option<SpaceId>) -> Option<Kept> {
    /// What a slot measured, by its directory and when that was put there.
    static MEASURED: Mutex<Option<HashMap<[i64; 4], u64>>> = Mutex::new(None);
    const REMEMBERED: usize = 10_000;

    let meta = std::fs::symlink_metadata(&path).ok()?;
    // The time of the last change of the directory itself, which the move to
    // its place sets and nothing that a build does can: its entries and the
    // time of its contents were the build's to choose.
    let used = (meta.ctime(), meta.ctime_nsec());
    let this = |meta: &Metadata| {
        [
            meta.dev().cast_signed(),
            meta.ino().cast_signed(),
            meta.ctime(),
            meta.ctime_nsec(),
        ]
    };
    let id = this(&meta);
    let known = || MEASURED.lock().unwrap_or_else(PoisonError::into_inner);
    let found = known().as_ref().and_then(|sizes| sizes.get(&id).copied());
    let size = match found {
        Some(size) => size,
        None => {
            let size = measure(&path, &meta);
            // Not when a build took it while it was measured.
            let after = std::fs::symlink_metadata(&path).ok()?;
            if this(&after) != id {
                return None;
            }
            let mut known = known();
            let sizes = known.get_or_insert_default();
            if sizes.len() >= REMEMBERED {
                sizes.clear();
            }
            sizes.insert(id, size);
            size
        }
    };
    Some(Kept {
        path,
        space,
        used,
        size,
    })
}

fn size_of(path: &Path) -> u64 {
    std::fs::symlink_metadata(path).map_or(0, |meta| measure(path, &meta))
}

/// What a tree takes on the disk. Links are not followed. Hostile code made the
/// tree, and the helper has limited how many entries and levels it has.
fn measure(path: &Path, meta: &Metadata) -> u64 {
    let mut size = on_disk(meta);
    if meta.is_dir() {
        for path in names(path).unwrap_or_default() {
            if let Ok(meta) = std::fs::symlink_metadata(&path) {
                size = size.saturating_add(measure(&path, &meta));
            }
        }
    }
    size
}

/// What may be left of builds and spaces, as it was before anybody was asked
/// what runs.
struct Found {
    /// What had the name of a build and is old enough.
    of_builds: Vec<(BuildId, PathBuf)>,
    /// What nobody needs, whatever runs.
    to_remove: Vec<PathBuf>,
    /// The directories of spaces, each with its slots.
    spaces: Vec<(SpaceId, PathBuf, Vec<PathBuf>)>,
    /// What lies among them under a name that the Hub does not give.
    strange: Vec<PathBuf>,
}

fn look(layout: &Layout, now: Millis) -> io::Result<Found> {
    let old = |path: &Path, than: Duration| {
        std::fs::symlink_metadata(path).is_ok_and(|meta| {
            let than = i64::try_from(than.as_millis()).unwrap_or(i64::MAX);
            meta.mtime().saturating_mul(1000).saturating_add(than) <= now
        })
    };
    let mut found = Found {
        of_builds: Vec::new(),
        to_remove: names(&layout.cargo_removing())?,
        spaces: Vec::new(),
        strange: Vec::new(),
    };
    for dir in [layout.cargo_all_incoming(), layout.cargo_all_crates()] {
        for path in names(&dir)? {
            if let Some(build) = parsed(&path).filter(|_| old(&path, LEFT_BEHIND)) {
                found.of_builds.push((build, path));
            }
        }
    }
    for path in names(&layout.cargo_archives())? {
        if is_unfinished(&path) && old(&path, NEVER_FINISHED) {
            found.to_remove.push(path);
        }
    }
    for path in names(&layout.cargo_all_targets())? {
        match parsed(&path) {
            Some(space) => {
                let slots = names(&path)?;
                found.spaces.push((space, path, slots));
            }
            None => found.strange.push(path),
        }
    }
    Ok(found)
}

/// Runs work on many files off the runtime's threads.
async fn aside<T: Send + 'static>(
    what: &'static str,
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| internal(format!("{what}: {e}")))?
        .map_err(|e| crate::util::io_error(what, &e))
}

impl<S: Store + 'static> Deployer<S> {
    /// What the build of a Rust environment may use of earlier ones, and what
    /// the log says of it. `None` without a cache.
    pub(crate) async fn cache_for(
        &self,
        space: &Space,
        plan: &EnvironmentPlan,
        caches: bool,
        asked: &Asked,
        log: &DeployLog,
    ) -> Result<Option<BuildCache>> {
        let strategy = self.inner.config.cache.strategy;
        if !matches!(plan, EnvironmentPlan::RustCargo { .. })
            || !caches
            || strategy == CacheStrategy::None
        {
            if asked.clean_build {
                log.hub("this build has no cache, so a clean build is a build as always");
            }
            return Ok(None);
        }
        let person = asked.person.filter(|_| !asked.clean_build);
        if asked.clean_build {
            log.hub("a clean build: nothing that an earlier build compiled is used");
        } else if person.is_none() {
            log.hub(
                "no signed-in person asked for this build, so it compiles everything: what was \
                 compiled is kept for the person who signs in with `openseat login` or in a \
                 browser, not for a token made for a program, a followed Git source or a rebuild",
            );
        }
        let generation = self.inner.store.cargo_cache_generation(space.id).await?;
        Ok(BuildCache::of(CacheScope::of(strategy, person, generation)))
    }

    /// Makes room in the cache, before and after a build that uses it. What
    /// fails costs room on the disk and no deployment.
    pub(crate) async fn make_room_in_cache(&self, space: SpaceId, log: &DeployLog) {
        let layout = self.inner.layout.clone();
        let max = self.inner.config.cache.max_size.as_bytes();
        let pruned = aside("the cache of Rust builds", move || {
            let data = layout.data_dir().to_path_buf();
            prune(&layout, max, &|| disk_is_low(&data), &remove_twice)
        })
        .await;
        match pruned {
            Ok(pruned) => {
                if pruned.slots + pruned.archives > 0 {
                    tracing::info!(?pruned, "the cache of Rust builds was made smaller");
                }
                if let Some((_, size)) = pruned.too_large.iter().find(|(of, _)| *of == space) {
                    log.hub(&format!(
                        "what this space's build compiled takes {} MiB, which is more than \
                         `cache.max_size`, so it is not kept; the next build compiles everything",
                        size.div_ceil(1 << 20)
                    ));
                }
            }
            Err(e) => tracing::warn!("the cache of Rust builds was not pruned: {}", e.message),
        }
    }

    /// Clears what is kept for a space's Rust builds: the next build of anybody
    /// compiles everything. The generation is raised first, so that a build
    /// that runs now keeps nothing and no later one asks for what is there.
    pub async fn clear_cache(
        &self,
        space: &Space,
        user: UserId,
        client: Option<IpAddr>,
    ) -> Result<CacheCleared> {
        let inner = &self.inner;
        self.runs_here(space)?;
        let generation = inner.store.next_cargo_cache_generation(space.id).await?;
        let freed_bytes = self.remove_slots_of(space.id).await;
        inner.events.record(
            Event::new("cache.cleared", self.now())
                .space(space.id)
                .actor(user, client)
                .detail(json!({ "generation": generation, "freed_bytes": freed_bytes })),
        );
        // The cache is cleared whatever becomes of these questions.
        let (serving_from_cache, deploying_from_cache) =
            self.still_from_cache(space.id).await.unwrap_or_else(|e| {
                tracing::warn!(
                    space = %space.id,
                    "what of a cleared cache may still serve is not known: {}",
                    e.message
                );
                (true, true)
            });
        Ok(CacheCleared {
            generation,
            freed_bytes,
            serving_from_cache,
            deploying_from_cache,
        })
    }

    /// Whether the serving version may have been built with the cache, and
    /// whether a deployment under way may put such a one into service. No record
    /// says it of an environment, so the first is "yes" for every Rust build on a
    /// backend that can have a cache, also when the cache is off now: the
    /// version may be from before.
    async fn still_from_cache(&self, space: SpaceId) -> Result<(bool, bool)> {
        let inner = &self.inner;
        // Asked before the version: one that ends in between is then active. One
        // that waits for the space's lock has not begun and uses nothing of
        // before the clearing.
        let under_way = (inner.store.list_unfinished_deployments().await?.iter())
            .any(|row| row.space_id == space && row.state != DeploymentState::Queued);
        let Some(space) = inner.store.space(space).await? else {
            return Ok((false, false));
        };
        let caches = |name: &str| {
            let named = inner.backends.get(name);
            named.is_some_and(|named| named.backend.caches_rust())
        };
        let version = match space.active_version_id {
            Some(id) => inner.store.version(id).await?,
            None => None,
        };
        let kind = match version.as_ref().and_then(|version| version.environment_id) {
            Some(id) => inner.store.environment(id).await?.map(|row| row.kind),
            None => None,
        };
        let serves = kind == Some(EnvironmentKind::RustCargo)
            && (version.and_then(|version| version.backend)).is_some_and(|name| caches(&name));
        let builds_rust = match kind {
            Some(kind) => kind == EnvironmentKind::RustCargo,
            None => self.may_build_rust(&space.content_type),
        };
        // It may be on its way to another backend.
        let deploys = under_way && builds_rust && inner.backends.names().into_iter().any(caches);
        Ok((serves, deploys))
    }

    /// Whether a space of the type may have Rust builds, as far as its type says.
    fn may_build_rust(&self, content_type: &str) -> bool {
        matches!(content_type, "rust" | "script-rust")
            || (self.inner.registry.get(content_type))
                .is_none_or(|defined| defined.origin != Origin::Builtin)
    }

    /// Removes the slots of a space, as far as that is possible now: the
    /// clean-up removes what is left. How many bytes they took.
    pub(crate) async fn remove_slots_of(&self, space: SpaceId) -> u64 {
        let layout = self.inner.layout.clone();
        aside("the cache of a space", move || clear_slots(&layout, space))
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(%space, "{}; the hourly clean-up removes it", e.message);
                0
            })
    }

    /// Removes what is left of builds that no longer run, of earlier
    /// generations and of deleted spaces, of this node and of every other, and
    /// then what is more than `cache.max_size`. Under the lease `retention`.
    pub(crate) async fn clean_cargo_cache(&self, now: Millis) -> Result<u64> {
        let inner = &self.inner;
        let layout = inner.layout.clone();
        // Looked at first: what comes after this is not removed.
        let found = aside("the cache of Rust builds", move || look(&layout, now)).await?;
        let mut gone = found.to_remove;
        if !found.of_builds.is_empty() {
            // A build writes its note before it makes a directory, and the note
            // is a running build's while a claim names its tree.
            let layout = inner.layout.clone();
            let notes = aside("the notes of builds", move || noted_builds(&layout)).await?;
            let claimed: HashSet<String> =
                inner.store.recorded_trees().await?.into_iter().collect();
            let running: Vec<Option<BuildId>> = notes
                .into_iter()
                .filter(|(tree, _)| claimed.contains(tree))
                .map(|(_, build)| build)
                .collect();
            // One that cannot be read may name any of them.
            if !running.contains(&None) {
                let left = found.of_builds.into_iter();
                let left = left.filter(|(build, _)| !running.contains(&Some(*build)));
                gone.extend(left.map(|(_, path)| path));
            }
        }
        let mut slots = found.strange;
        for (space, dir, kept) in found.spaces {
            if inner.store.space(space).await?.is_none() {
                slots.push(dir);
                continue;
            }
            let current = inner.store.cargo_cache_generation(space).await?;
            slots.extend(kept.into_iter().filter(|slot| {
                let name = slot.file_name().and_then(|name| name.to_str());
                name.and_then(slot_generation).is_none_or(|of| of < current)
            }));
        }
        let layout = inner.layout.clone();
        let cache = &inner.config.cache;
        // A cache that was turned off is of no use to anybody.
        let max = match cache.strategy {
            CacheStrategy::None => 0,
            CacheStrategy::Curated => cache.max_size.as_bytes(),
        };
        aside("the cache of Rust builds", move || {
            let mut removed = 0;
            let mut failed = None;
            let gone = gone.iter().map(|path| remove_twice(path));
            for done in gone.chain(slots.iter().map(|path| retire(&layout, path))) {
                match done {
                    Ok(()) => removed += 1,
                    Err(e) => failed = Some(e),
                }
            }
            let data = layout.data_dir().to_path_buf();
            let pruned = prune(&layout, max, &|| disk_is_low(&data), &remove_twice)?;
            match failed {
                Some(e) => Err(e),
                None => Ok(removed + pruned.slots + pruned.archives),
            }
        })
        .await
    }
}

/// What a person is told of a failed build that had begun with what an earlier
/// one compiled, which may be why (D25).
pub(crate) fn kept_target_hint(space: &str) -> String {
    format!(
        "The build began with what an earlier build of yours had compiled. If that is why it \
         failed, `openseat deploy --clean-build` builds without it, and `openseat cache clear \
         --space {space}` removes it"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A slot that was taken from the cache and whose files cannot be removed is
    /// gone for the limit: no other goes in its place, now or the next time. The
    /// next pass tries it first.
    #[test]
    fn a_slot_that_cannot_be_wholly_removed_costs_no_other() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let slots: Vec<PathBuf> = (1..=3)
            .map(|n| {
                let dir = (layout.cargo_targets(SpaceId::new())).join(format!("{n:064x}"));
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join("x"), vec![1; 1 << 20]).unwrap();
                std::thread::sleep(Duration::from_millis(20));
                dir
            })
            .collect();
        let there = || slots.iter().map(|slot| slot.exists()).collect::<Vec<_>>();
        let limit = 5 << 19;
        for _ in 0..2 {
            let refuses = |_: &Path| Err(io::Error::other("no"));
            let pruned = prune(&layout, limit, &|| false, &refuses).unwrap();
            assert_eq!(there(), [false, true, true], "{pruned:?}");
            assert!(pruned.kept_bytes <= limit, "{pruned:?}");
            assert!(pruned.stuck_bytes >= 1 << 20, "{pruned:?}");
            assert_eq!(pruned.freed_bytes, 0);
        }
        let asked = Mutex::new(Vec::new());
        let removes = |path: &Path| {
            asked.lock().unwrap().push(path.to_owned());
            remove_tree(path)
        };
        let pruned = prune(&layout, 3 << 19, &|| false, &removes).unwrap();
        assert_eq!(there(), [false, false, true]);
        assert_eq!(pruned.stuck_bytes, 0);
        let asked = asked.into_inner().unwrap();
        assert_eq!(asked.len(), 2, "what was left, then the second: {asked:?}");
        assert!(names(&layout.cargo_removing()).unwrap().is_empty());
    }
}
