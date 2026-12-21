//! The token scopes of today (`read`, `deploy`, `deploy:<space>`, `run`,
//! `run:<space>`, `admin`) as sets of permissions (design `roles.md`, §5).

use super::{CATALOGUE, LegacyWord, PermSet};
use crate::api::tokens::TokenScope;
use crate::id::SpaceName;
use std::collections::BTreeMap;

/// The permissions whose entry lists `word`.
pub const fn legacy_word(word: LegacyWord) -> PermSet {
    let mut bits = PermSet::EMPTY;
    let mut i = 0;
    while i < CATALOGUE.len() {
        let mut j = 0;
        while j < CATALOGUE[i].legacy.len() {
            if CATALOGUE[i].legacy[j] as u8 == word as u8 {
                bits = bits.with(CATALOGUE[i].perm);
            }
            j += 1;
        }
        i += 1;
    }
    bits
}

/// What the scopes of a credential give: some permissions everywhere, and
/// more in single spaces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopeGrant {
    everywhere: PermSet,
    limited: BTreeMap<SpaceName, PermSet>,
}

impl ScopeGrant {
    /// A sign-in session, or the word `admin`: everything.
    pub fn all() -> ScopeGrant {
        ScopeGrant {
            everywhere: PermSet::all(),
            limited: BTreeMap::new(),
        }
    }

    /// `None` is a sign-in session. The words of a token combine by union.
    pub fn of_scopes(scopes: Option<&[TokenScope]>) -> ScopeGrant {
        let Some(scopes) = scopes else {
            return ScopeGrant::all();
        };
        let mut grant = ScopeGrant {
            everywhere: PermSet::EMPTY,
            limited: BTreeMap::new(),
        };
        for scope in scopes {
            match scope {
                TokenScope::Admin => return ScopeGrant::all(),
                TokenScope::Read => grant.add(None, LegacyWord::Read),
                TokenScope::Deploy { space: None } => grant.add(None, LegacyWord::Deploy),
                TokenScope::Run { space: None } => grant.add(None, LegacyWord::Run),
                TokenScope::Deploy { space } => grant.add(space.as_ref(), LegacyWord::DeployIn),
                TokenScope::Run { space } => grant.add(space.as_ref(), LegacyWord::RunIn),
            }
        }
        grant
    }

    fn add(&mut self, space: Option<&SpaceName>, word: LegacyWord) {
        let set = legacy_word(word);
        match space {
            None => self.everywhere = self.everywhere | set,
            Some(name) => {
                let held = self.limited.entry(name.clone()).or_default();
                *held = *held | set;
            }
        }
    }

    /// What the scopes give for a request about `space`, or about no space.
    pub fn covers(&self, space: Option<&SpaceName>) -> PermSet {
        match space.and_then(|name| self.limited.get(name)) {
            Some(more) => self.everywhere | *more,
            None => self.everywhere,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::{Class, Kind, Perm};

    fn grant(words: &[&str]) -> ScopeGrant {
        let scopes: Vec<TokenScope> = words.iter().map(|w| w.parse().unwrap()).collect();
        ScopeGrant::of_scopes(Some(&scopes))
    }

    const WORDS: [&str; 6] = [
        "read",
        "deploy",
        "deploy:sales",
        "run",
        "run:sales",
        "admin",
    ];

    fn subsets() -> Vec<Vec<&'static str>> {
        (0..64u32)
            .map(|mask| {
                (0..6)
                    .filter(|i| mask >> i & 1 == 1)
                    .map(|i| WORDS[i])
                    .collect()
            })
            .collect()
    }

    fn spaces() -> [Option<SpaceName>; 3] {
        [
            None,
            Some("sales".parse().unwrap()),
            Some("other".parse().unwrap()),
        ]
    }

    #[test]
    fn each_legacy_word_gives_what_the_table_of_section_5_says() {
        use Perm::*;
        let (sales, other): (SpaceName, SpaceName) =
            ("sales".parse().unwrap(), "other".parse().unwrap());
        let read_space = PermSet::kind(Kind::Space).of_class(Class::Read);
        let deploy_space = PermSet::kind(Kind::Space).without(SpaceRunsStart);
        let read = read_space | PermSet::of(&[AccountRead, AccountTokens]);
        assert_eq!(grant(&["read"]).covers(None), read);
        assert_eq!(grant(&["read"]).covers(Some(&sales)), read);
        let deploy = deploy_space
            | PermSet::of(&[ServerSpacesCreate, AccountRead, AccountTokens, AccountEdit]);
        assert_eq!(grant(&["deploy"]).covers(None), deploy);
        assert_eq!(grant(&["deploy:sales"]).covers(None), PermSet::EMPTY);
        assert_eq!(
            grant(&["deploy:sales"]).covers(Some(&sales)),
            deploy_space.with(ServerSpacesCreate)
        );
        assert_eq!(
            grant(&["deploy:sales"]).covers(Some(&other)),
            PermSet::EMPTY
        );
        assert_eq!(
            grant(&["run"]).covers(None),
            read_space.with(SpaceRunsStart).with(AccountRead)
        );
        assert_eq!(
            grant(&["run:sales"]).covers(Some(&sales)),
            read_space.with(SpaceRunsStart)
        );
        assert_eq!(grant(&["run:sales"]).covers(None), PermSet::EMPTY);
        assert_eq!(grant(&["admin"]).covers(None), PermSet::all());
        assert_eq!(ScopeGrant::of_scopes(None), ScopeGrant::all());
        assert_eq!(
            ScopeGrant::of_scopes(Some(&[])).covers(None),
            PermSet::EMPTY
        );
    }

    #[test]
    fn the_words_of_a_token_combine_by_union() {
        for subset in subsets() {
            let together = grant(&subset);
            for space in spaces() {
                let union = subset.iter().fold(PermSet::EMPTY, |all, w| {
                    all | grant(&[w]).covers(space.as_ref())
                });
                assert_eq!(
                    together.covers(space.as_ref()),
                    union,
                    "{subset:?} {space:?}"
                );
            }
        }
    }

    #[test]
    fn a_scope_that_gives_a_space_permission_in_a_space_also_gives_space_open_there() {
        let space_perms = PermSet::kind(Kind::Space);
        for subset in subsets() {
            for space in spaces() {
                let covered = grant(&subset).covers(space.as_ref());
                if !(covered & space_perms).is_empty() {
                    assert!(covered.contains(Perm::SpaceOpen), "{subset:?} {space:?}");
                }
            }
        }
    }
}
