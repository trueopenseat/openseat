//! Container-side ids and host ids (C76, C104).
//!
//! Container id N is host id `S + N - 1`, where S starts the runtime
//! user's subordinate range; the runtime's `info` says so in its mapping,
//! and the kind reads it from there rather than from `/etc/subuid`: what
//! Podman applies is what counts. A space's id comes from the records
//! (`Records::allocate_container_uid`), from `space_uids`. Builds take
//! theirs from `build_uids` (4.3-G); no build runs in this piece, so none
//! is held.

use crate::podman::api::IdMap;
use crate::set::Records;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::SpaceId;

/// The host id of container id `id` by the runtime's mapping (`info`'s
/// `host.idMappings.uidmap`). `None` when the mapping does not hold it.
pub fn host_id(map: &[IdMap], id: u32) -> Option<u32> {
    map.iter().find_map(|m| {
        let offset = id.checked_sub(m.container_id)?;
        (offset < m.size)
            .then(|| m.host_id.checked_add(offset))
            .flatten()
    })
}

/// Whether the mapping holds every container id from `first` to `last`
/// (C71: 1 to 65,536).
pub fn covers(map: &[IdMap], first: u32, last: u32) -> bool {
    let mut next = u64::from(first);
    let last = u64::from(last);
    while next <= last {
        let Some(m) = map.iter().find(|m| {
            let start = u64::from(m.container_id);
            (start..start + u64::from(m.size)).contains(&next)
        }) else {
            return false;
        };
        next = u64::from(m.container_id) + u64::from(m.size);
    }
    true
}

/// The container id the probes of establishment run as: one in neither
/// range, below 65,534 (`nobody`) and from 1000, the highest such whose
/// id below (the peer probe's "other space", C134(6), F20) is in neither
/// range either. `None` when the two ranges leave no such pair.
pub fn probe_id(space_uids: (u32, u32), build_uids: (u32, u32)) -> Option<u32> {
    let held = |id: u32| {
        (space_uids.0..=space_uids.1).contains(&id) || (build_uids.0..=build_uids.1).contains(&id)
    };
    (openseat_types::podman::RESERVED_UIDS_BELOW + 1..openseat_types::podman::NOBODY_UID)
        .rev()
        .find(|id| !held(*id) && !held(*id - 1))
}

/// The space's container-side id: its own, or the lowest free one of
/// `range`, recorded for it. Every id held: `backend.uids_exhausted`.
pub async fn allocate(records: &dyn Records, space: SpaceId, range: (u32, u32)) -> Result<u32> {
    match records
        .allocate_container_uid(space, range.0, range.1)
        .await?
    {
        Some(uid) => Ok(uid),
        None => Err(Error::new(
            ErrorCode::BackendUidsExhausted,
            format!(
                "every container-side id of space_uids [{}, {}] is held by a space; a new space \
                 cannot be prepared on this backend until one is freed, or space_uids is widened",
                range.0, range.1
            ),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map() -> Vec<IdMap> {
        vec![
            IdMap {
                container_id: 0,
                host_id: 991,
                size: 1,
            },
            IdMap {
                container_id: 1,
                host_id: 1_010_000,
                size: 65_536,
            },
        ]
    }

    #[test]
    fn container_ids_map_onto_the_subordinate_range() {
        assert_eq!(host_id(&map(), 0), Some(991));
        assert_eq!(host_id(&map(), 1), Some(1_010_000));
        assert_eq!(host_id(&map(), 10_001), Some(1_020_000));
        assert_eq!(host_id(&map(), 65_536), Some(1_075_535));
        assert_eq!(host_id(&map(), 65_537), None);
        assert!(covers(&map(), 1, 65_536));
        assert!(!covers(&map(), 1, 65_537));
        assert!(!covers(&map()[..1], 1, 2));
    }

    #[test]
    fn the_probe_id_is_in_neither_range() {
        assert_eq!(probe_id((10_000, 60_000), (9000, 9999)), Some(65_533));
        assert_eq!(probe_id((1000, 65_533), (9000, 9999)), None);
        assert_eq!(probe_id((60_000, 65_533), (1000, 59_999)), None);
        // The peer's id, one below, is a space's: not this pair.
        assert_eq!(probe_id((60_000, 65_532), (1000, 59_999)), None);
        assert_eq!(probe_id((60_000, 65_531), (1000, 59_999)), Some(65_533));
    }
}
