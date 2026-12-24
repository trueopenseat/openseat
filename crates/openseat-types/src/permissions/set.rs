//! A set of permissions as a bit set, in memory only.

use super::{CATALOGUE, Class, Kind, Perm};
use std::fmt;
use std::ops::{BitAnd, BitOr};

/// A set of [`Perm`]: bit `i` is the permission numbered `i`. Nothing stores
/// the bits.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct PermSet(u64);

impl PermSet {
    pub const EMPTY: PermSet = PermSet(0);

    pub const fn of(perms: &[Perm]) -> PermSet {
        let mut bits = 0;
        let mut i = 0;
        while i < perms.len() {
            bits |= 1 << perms[i] as u8;
            i += 1;
        }
        PermSet(bits)
    }

    pub const fn all() -> PermSet {
        PermSet((1 << CATALOGUE.len()) - 1)
    }

    /// Every permission of one kind.
    pub const fn kind(kind: Kind) -> PermSet {
        let mut bits = 0;
        let mut i = 0;
        while i < CATALOGUE.len() {
            if CATALOGUE[i].kind as u8 == kind as u8 {
                bits |= 1 << i;
            }
            i += 1;
        }
        PermSet(bits)
    }

    /// The permissions of this set that are of `class`.
    pub const fn of_class(self, class: Class) -> PermSet {
        let mut bits = 0;
        let mut i = 0;
        while i < CATALOGUE.len() {
            if CATALOGUE[i].class as u8 == class as u8 {
                bits |= 1 << i;
            }
            i += 1;
        }
        PermSet(bits & self.0)
    }

    pub const fn with(self, p: Perm) -> PermSet {
        PermSet(self.0 | 1 << p as u8)
    }

    pub const fn without(self, p: Perm) -> PermSet {
        PermSet(self.0 & !(1 << p as u8))
    }

    pub const fn union(self, other: PermSet) -> PermSet {
        PermSet(self.0 | other.0)
    }

    pub const fn intersection(self, other: PermSet) -> PermSet {
        PermSet(self.0 & other.0)
    }

    pub const fn difference(self, other: PermSet) -> PermSet {
        PermSet(self.0 & !other.0)
    }

    pub const fn contains(self, p: Perm) -> bool {
        self.0 >> p as u8 & 1 == 1
    }

    pub const fn is_superset(self, other: PermSet) -> bool {
        other.0 & !self.0 == 0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub const fn len(self) -> u32 {
        self.0.count_ones()
    }

    /// The permissions in catalogue order.
    pub fn iter(self) -> impl Iterator<Item = Perm> {
        Perm::ALL.into_iter().filter(move |p| self.contains(*p))
    }

    /// The names, sorted.
    pub fn names(self) -> Vec<&'static str> {
        let mut names: Vec<_> = self.iter().map(Perm::name).collect();
        names.sort_unstable();
        names
    }
}

impl BitOr for PermSet {
    type Output = PermSet;

    fn bitor(self, other: PermSet) -> PermSet {
        self.union(other)
    }
}

impl BitAnd for PermSet {
    type Output = PermSet;

    fn bitand(self, other: PermSet) -> PermSet {
        self.intersection(other)
    }
}

impl FromIterator<Perm> for PermSet {
    fn from_iter<I: IntoIterator<Item = Perm>>(iter: I) -> PermSet {
        iter.into_iter().fold(PermSet::EMPTY, PermSet::with)
    }
}

impl fmt::Debug for PermSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.names()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_set_holds_what_was_put_in_and_combines_by_union_and_intersection() {
        let a = PermSet::of(&[Perm::SpaceOpen, Perm::SpaceDeploy]);
        let b = PermSet::of(&[Perm::SpaceDeploy, Perm::AccountRead]);
        assert!(a.contains(Perm::SpaceOpen) && !a.contains(Perm::AccountRead));
        assert_eq!((a | b).len(), 3);
        assert_eq!(a & b, PermSet::of(&[Perm::SpaceDeploy]));
        assert_eq!(a.difference(b), PermSet::of(&[Perm::SpaceOpen]));
        assert!((a | b).is_superset(a) && !a.is_superset(b));
        assert_eq!(PermSet::all().len(), 46);
        assert_eq!(PermSet::EMPTY.iter().count(), 0);
        assert!(PermSet::EMPTY.is_empty() && !a.is_empty());
        assert_eq!(
            (a | b).names(),
            ["account.read", "space.deploy", "space.open"]
        );
        assert_eq!(a.iter().collect::<PermSet>(), a);
        assert_eq!(a.with(Perm::AccountRead).without(Perm::AccountRead), a);
        assert_eq!(format!("{a:?}"), r#"["space.deploy", "space.open"]"#);
    }
}
