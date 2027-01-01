//! `galaxies.enabled = false` (galaxies, GX-78): what keeps a Hub from
//! starting so. Everything of a galaxy is refused on such a Hub, so a galaxy
//! that is there, or a deleted volume that only an administrator can bring
//! back, would be out of reach and nobody would notice.

use openseat_store::HubStore;
use openseat_store::model::{Volume, VolumeState};
use openseat_store::repo::{GalaxyRepo, VolumeRepo};
use openseat_types::api::Timestamp;

/// The most galaxies and volumes that are named.
const NAMED: usize = 10;

/// The states of a deleted volume that still has a row.
pub(crate) const HELD: [VolumeState; 2] = [VolumeState::Deleting, VolumeState::Removing];

/// What is left of galaxies in the database.
pub(crate) struct Left {
    /// The names of all galaxies, in order.
    pub galaxies: Vec<String>,
    /// The deleted volumes whose data is not removed yet. Each is in a
    /// galaxy, which cannot be deleted before.
    pub held: Vec<Volume>,
}

impl Left {
    pub(crate) async fn of(store: &HubStore) -> Result<Left, String> {
        let text = |e: openseat_store::repo::StoreError| {
            format!("the galaxies in the database cannot be read: {e}")
        };
        let galaxies = store.list_galaxies().await.map_err(text)?;
        Ok(Left {
            galaxies: galaxies.iter().map(|g| g.name.to_string()).collect(),
            held: store.volumes_in(&HELD).await.map_err(text)?,
        })
    }

    /// Why a Hub with galaxies turned off does not start, and what to do.
    pub(crate) fn refusal(&self) -> Option<String> {
        if self.galaxies.is_empty() && self.held.is_empty() {
            return None;
        }
        let mut text = "`galaxies.enabled` is false, and ".to_owned();
        text.push_str(&match self.galaxies.len() {
            0 => "a deleted volume of a galaxy is still held".to_owned(),
            1 => format!("this Hub has the galaxy {}", named(&self.galaxies)),
            n => format!("this Hub has {n} galaxies: {}", named(&self.galaxies)),
        });
        text.push_str(
            ". Nobody could reach them. To keep them, set `galaxies.enabled` to true again, or \
             take the line out. To have none, do that too and start the Hub, move the spaces of \
             each galaxy out or delete them, delete its volumes, delete it with `openseat galaxy \
             delete`, and then set the key to false",
        );
        if !self.held.is_empty() {
            let volumes: Vec<String> = self.held.iter().map(|v| v.name.to_string()).collect();
            text.push_str(&format!(
                ". A galaxy cannot be deleted while a deleted volume of it is held, which {} now: \
                 {}",
                if volumes.len() == 1 {
                    "one is".to_owned()
                } else {
                    format!("{} are", volumes.len())
                },
                named(&volumes)
            ));
            if let Some(until) = self.held.iter().filter_map(|v| v.delete_after).max() {
                text.push_str(&format!(
                    ". The Hub removes them by itself with galaxies turned on, the last one after \
                     {}",
                    Timestamp::from_millis(until)
                ));
            }
        }
        Some(text)
    }
}

/// The first [`NAMED`] of the names, and how many more there are.
fn named(names: &[String]) -> String {
    let shown: Vec<String> = names
        .iter()
        .take(NAMED)
        .map(|name| format!("`{name}`"))
        .collect();
    let others = names.len() - shown.len();
    match others {
        0 => shown.join(", "),
        1 => format!("{} and 1 other", shown.join(", ")),
        n => format!("{} and {n} others", shown.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn left(count: usize) -> Left {
        Left {
            galaxies: (1..=count).map(|n| format!("galaxy-{n:02}")).collect(),
            held: Vec::new(),
        }
    }

    #[test]
    fn a_refusal_names_ten_galaxies_and_counts_the_others() {
        assert_eq!(left(0).refusal(), None);
        let one = left(1).refusal().unwrap();
        assert!(one.contains("the galaxy `galaxy-01`. "), "{one}");
        let ten = left(10).refusal().unwrap();
        assert!(ten.contains("10 galaxies: `galaxy-01`, "), "{ten}");
        assert!(ten.contains("`galaxy-10`. "), "{ten}");
        let eleven = left(11).refusal().unwrap();
        assert!(eleven.contains("`galaxy-10` and 1 other. "), "{eleven}");
        let many = left(14).refusal().unwrap();
        assert!(many.contains("14 galaxies: "), "{many}");
        assert!(many.contains("`galaxy-10` and 4 others. "), "{many}");
        assert!(!many.contains("galaxy-11"), "{many}");
        for word in ["openseat galaxy delete", "`galaxies.enabled` to true"] {
            assert!(many.contains(word), "{word}: {many}");
        }
    }
}
