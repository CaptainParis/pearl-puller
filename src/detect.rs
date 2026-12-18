//! Spotting stasis chambers. Pure logic: the caller feeds it entity ids,
//! ticks and world lookups, so it tests without a server.

use std::collections::{HashMap, HashSet};

use azalea::{
    BlockPos,
    registry::{builtin::BlockKind, tags::blocks::TRAPDOORS},
};
use uuid::Uuid;

/// A pearl counts as parked only after it has existed this long (~5 s).
pub const SETTLE_TICKS: u64 = 100;
/// How long to keep looking for a pearl's thrower before giving up (~2 s).
pub const OWNER_LOOKUP_TICKS: u64 = 40;
/// A pearl not yet found in a chamber is looked at again this often.
pub const SETTLE_RETRY_TICKS: u64 = 20;
/// A pearl still in no chamber this long after it appeared (~30 s) is
/// left alone.
pub const SETTLE_GIVE_UP_TICKS: u64 = 600;
/// Cap on tracked pearls not in a chamber, so a pearl farm can't grow
/// memory forever. Pearls in chambers don't count, so a big base doesn't
/// block new pearls.
pub const MAX_TRACKED: usize = 256;
/// Hard cap on all tracked pearls, those in chambers too.
pub const MAX_TRACKED_ALL: usize = 4096;
/// How far above the pearl's block its trapdoor may be.
pub const COLUMN_RANGE: i32 = 2;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Owner {
    /// The thrower's entity id from the add-entity `data` field, not yet
    /// matched to a visible player.
    Pending(i32),
    Known(Uuid),
    /// No thrower, or the thrower was never seen. Never pullable.
    Unknown,
}

#[derive(Clone, Debug)]
pub struct Pearl {
    pub uuid: Uuid,
    pub owner: Owner,
    pub first_seen: u64,
    pub trapdoor: Option<BlockPos>,
    /// The tick of the last look for its chamber.
    last_try: Option<u64>,
}

#[derive(Default)]
pub struct Tracker {
    pearls: HashMap<i32, Pearl>,
    /// Ids of pearls with no trapdoor yet, and with an owner still
    /// `Pending`: kept as they change, so a tick with none of either scans
    /// nothing.
    loose_ids: HashSet<i32>,
    pending_ids: HashSet<i32>,
    next_scan: u64,
}

impl Tracker {
    /// A pearl entity appeared. `thrower` is the add-entity `data` field and
    /// `lookup` maps an entity id to the UUID of a player we can see. `known`
    /// is the owner already on file for this pearl UUID (a pearl keeps its
    /// UUID across its owner's logouts and our restarts). The owner is bound
    /// here, on first sight, and never from proximity. Returns false if the
    /// tracker is full.
    pub fn add(
        &mut self,
        id: i32,
        uuid: Uuid,
        thrower: i32,
        known: Option<Uuid>,
        tick: u64,
        lookup: impl Fn(i32) -> Option<Uuid>,
    ) -> bool {
        if !self.pearls.contains_key(&id)
            && (self.pearls.len() >= MAX_TRACKED_ALL || self.loose_ids.len() >= MAX_TRACKED)
        {
            return false;
        }
        let owner = match (known, thrower) {
            (Some(owner), _) => Owner::Known(owner),
            (None, 0) => Owner::Unknown,
            (None, t) => lookup(t).map_or(Owner::Pending(t), Owner::Known),
        };
        let pearl = Pearl {
            uuid,
            owner,
            first_seen: tick,
            trapdoor: None,
            last_try: None,
        };
        if let Some(old) = self.pearls.remove(&id) {
            self.count(id, &old, false);
        }
        self.count(id, &pearl, true);
        self.pearls.insert(id, pearl);
        self.next_scan = self.next_scan.min(tick.saturating_add(SETTLE_TICKS));
        true
    }

    /// Add `pearl`'s id to the sets, or take it out.
    fn count(&mut self, id: i32, pearl: &Pearl, add: bool) {
        if pearl.trapdoor.is_none() {
            if add {
                self.loose_ids.insert(id);
            } else {
                self.loose_ids.remove(&id);
            }
        }
        if matches!(pearl.owner, Owner::Pending(_)) {
            if add {
                self.pending_ids.insert(id);
            } else {
                self.pending_ids.remove(&id);
            }
        }
    }

    pub fn remove(&mut self, id: i32) -> Option<Pearl> {
        let pearl = self.pearls.remove(&id)?;
        self.count(id, &pearl, false);
        Some(pearl)
    }

    /// Our world went away (login, respawn, disconnect). Entity ids are only
    /// unique within one world, so everything we tracked is stale.
    pub fn clear(&mut self) {
        self.pearls.clear();
        self.loose_ids.clear();
        self.pending_ids.clear();
        self.next_scan = 0;
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.pearls.len()
    }

    /// Retry owner lookups for pearls whose thrower wasn't loaded yet (entity
    /// packets can arrive in either order). Gives up after
    /// [`OWNER_LOOKUP_TICKS`] instead of retrying forever.
    pub fn resolve_owners(&mut self, tick: u64, lookup: impl Fn(i32) -> Option<Uuid>) {
        if self.pending_ids.is_empty() {
            return;
        }
        let mut resolved = Vec::new();
        for &id in &self.pending_ids {
            let Some(pearl) = self.pearls.get_mut(&id) else {
                continue;
            };
            if let Owner::Pending(thrower) = pearl.owner {
                if let Some(uuid) = lookup(thrower) {
                    pearl.owner = Owner::Known(uuid);
                } else if tick.saturating_sub(pearl.first_seen) >= OWNER_LOOKUP_TICKS {
                    pearl.owner = Owner::Unknown;
                } else {
                    continue;
                }
                resolved.push(id);
            }
        }
        for id in resolved {
            self.pending_ids.remove(&id);
        }
    }

    /// Pearls to look for a chamber under, as `(entity id, pearl uuid)`:
    /// first after [`SETTLE_TICKS`], then every [`SETTLE_RETRY_TICKS`]
    /// until a trapdoor is found (a slow pearl may still be sinking) or
    /// [`SETTLE_GIVE_UP_TICKS`] have passed.
    pub fn take_settled(&mut self, tick: u64) -> Vec<(i32, Uuid)> {
        let mut out = Vec::new();
        // only a pearl with no trapdoor yet can be due
        if self.loose_ids.is_empty() || tick < self.next_scan {
            return out;
        }
        let mut next = u64::MAX;
        for &id in &self.loose_ids {
            let Some(pearl) = self.pearls.get_mut(&id) else {
                continue;
            };
            let age = tick.saturating_sub(pearl.first_seen);
            if age > SETTLE_GIVE_UP_TICKS {
                continue;
            }
            let pending = matches!(pearl.owner, Owner::Pending(_));
            let due = pearl
                .last_try
                .is_none_or(|t| tick >= t + SETTLE_RETRY_TICKS);
            if (SETTLE_TICKS..=SETTLE_GIVE_UP_TICKS).contains(&age)
                && due
                && pearl.trapdoor.is_none()
                && !pending
            {
                pearl.last_try = Some(tick);
                out.push((id, pearl.uuid));
                next = next.min(tick.saturating_add(SETTLE_RETRY_TICKS));
            } else if pending && age >= SETTLE_TICKS {
                next = next.min(tick.saturating_add(1));
            } else {
                let settle_due = pearl.first_seen.saturating_add(SETTLE_TICKS);
                let due_at = pearl.last_try.map_or(settle_due, |t| {
                    t.saturating_add(SETTLE_RETRY_TICKS).max(settle_due)
                });
                next = next.min(due_at);
            }
        }
        self.next_scan = next;
        out
    }

    pub fn set_trapdoor(&mut self, id: i32, trapdoor: BlockPos) {
        if let Some(pearl) = self.pearls.get_mut(&id) {
            if pearl.trapdoor.is_none() {
                self.loose_ids.remove(&id);
            }
            pearl.trapdoor = Some(trapdoor);
        }
    }

    /// The owner became known some other way (an imported chamber claimed
    /// the pearl), so later settles at its trapdoor don't count it as unknown.
    pub fn set_owner(&mut self, id: i32, owner: Uuid) {
        if let Some(pearl) = self.pearls.get_mut(&id) {
            if matches!(pearl.owner, Owner::Pending(_)) {
                self.pending_ids.remove(&id);
            }
            pearl.owner = Owner::Known(owner);
        }
    }

    /// Owners of every settled pearl sitting under/over this trapdoor.
    pub fn owners_at(&self, trapdoor: BlockPos) -> Vec<Owner> {
        let at = |p: &&Pearl| p.trapdoor == Some(trapdoor);
        self.pearls.values().filter(at).map(|p| p.owner).collect()
    }
}

/// Wooden and copper trapdoors open by hand; iron ones need redstone.
pub fn is_pull_trapdoor(kind: BlockKind) -> bool {
    kind != BlockKind::IronTrapdoor && TRAPDOORS.contains(&kind)
}

/// What a block in a pearl's column is, for [`find_trapdoor`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cell {
    /// Air: the pearl's column goes on.
    Air,
    /// Water or a bubble column (or plants that always hold water).
    Water,
    /// A trapdoor a hand can flip, and whether it's waterlogged.
    Trapdoor { waterlogged: bool },
    /// Anything else, an iron trapdoor too: it hides the trigger.
    Solid,
}

/// The trapdoor to flip for the pearl, as ZenithProxy's Pearl+ finds it:
/// the pearl floats in water (or a bubble column), and its trigger is the
/// first trapdoor at or up to [`COLUMN_RANGE`] blocks above it, with only
/// air or water in between. Never one below the pearl, nor one past a
/// solid block, which belong to other chambers in a stacked wall.
///
/// A chamber with two trapdoors has an open one on top that pearls drop
/// through and a waterlogged one in the water, which pulls: the lower one.
/// A pearl bobbing up into the top one's block still gets the lower one.
pub fn find_trapdoor(pearl: BlockPos, cell: impl Fn(BlockPos) -> Cell) -> Option<BlockPos> {
    let wet = |c: Cell| matches!(c, Cell::Water | Cell::Trapdoor { waterlogged: true });
    let (at, below) = (cell(pearl), cell(pearl.down(1)));
    if !wet(at) && !wet(below) {
        return None;
    }
    if at == (Cell::Trapdoor { waterlogged: false })
        && below == (Cell::Trapdoor { waterlogged: true })
    {
        return Some(pearl.down(1));
    }
    for dy in 0..=COLUMN_RANGE {
        let pos = pearl.up(dy);
        match if dy == 0 { at } else { cell(pos) } {
            Cell::Trapdoor { .. } => return Some(pos),
            Cell::Air | Cell::Water => {}
            Cell::Solid => return None,
        }
    }
    None
}

/// The trapdoor's owner, if every pearl at it has the same known owner.
/// Mixed or unknown owners mean nobody can pull it.
pub fn single_owner(owners: &[Owner]) -> Option<Uuid> {
    let mut found = None;
    for owner in owners {
        match (owner, found) {
            (Owner::Known(u), None) => found = Some(*u),
            (Owner::Known(u), Some(f)) if *u == f => {}
            _ => return None,
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uuid(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    /// The id sets the scans are skipped by match the pearls.
    fn counts_hold(t: &Tracker) {
        let loose_ids: HashSet<i32> = t
            .pearls
            .iter()
            .filter(|(_, p)| p.trapdoor.is_none())
            .map(|(&id, _)| id)
            .collect();
        let pending_ids: HashSet<i32> = t
            .pearls
            .iter()
            .filter(|(_, p)| matches!(p.owner, Owner::Pending(_)))
            .map(|(&id, _)| id)
            .collect();
        assert_eq!((&t.loose_ids, &t.pending_ids), (&loose_ids, &pending_ids));
    }

    #[test]
    fn counts_follow_every_change() {
        let mut t = Tracker::default();
        t.add(1, uuid(100), 7, None, 0, |_| None);
        t.add(2, uuid(101), 8, None, 0, |_| None);
        t.add(3, uuid(102), 0, None, 0, |_| None);
        counts_hold(&t);
        assert_eq!((t.loose_ids.len(), t.pending_ids.len()), (3, 2));
        t.set_trapdoor(3, BlockPos::new(0, 64, 0));
        t.set_trapdoor(3, BlockPos::new(1, 64, 0));
        t.set_owner(2, uuid(9));
        counts_hold(&t);
        t.resolve_owners(1, |id| (id == 7).then(|| uuid(1)));
        counts_hold(&t);
        assert_eq!((t.loose_ids.len(), t.pending_ids.len()), (2, 0));
        // the same id again replaces the pearl
        t.add(1, uuid(103), 5, None, 2, |_| None);
        counts_hold(&t);
        t.remove(1);
        t.remove(99);
        counts_hold(&t);
        assert_eq!((t.loose_ids.len(), t.pending_ids.len()), (1, 0));
        // a pearl waiting to settle is still found; none loose: no scan
        assert_eq!(t.take_settled(SETTLE_TICKS), [(2, uuid(101))]);
        t.clear();
        counts_hold(&t);
        assert!(t.take_settled(SETTLE_TICKS).is_empty());
    }

    #[test]
    fn owner_bound_on_first_sight() {
        let mut t = Tracker::default();
        t.add(1, uuid(100), 7, None, 0, |id| (id == 7).then(|| uuid(1)));
        assert_eq!(t.pearls[&1].owner, Owner::Known(uuid(1)));
        // a later, different lookup result doesn't rebind it
        t.resolve_owners(10, |_| Some(uuid(2)));
        assert_eq!(t.pearls[&1].owner, Owner::Known(uuid(1)));
    }

    #[test]
    fn known_pearl_keeps_its_owner() {
        let mut t = Tracker::default();
        t.add(1, uuid(100), 0, Some(uuid(5)), 0, |_| None);
        assert_eq!(t.pearls[&1].owner, Owner::Known(uuid(5)));
    }

    #[test]
    fn no_thrower_is_unknown() {
        let mut t = Tracker::default();
        t.add(1, uuid(100), 0, None, 0, |_| Some(uuid(1)));
        assert_eq!(t.pearls[&1].owner, Owner::Unknown);
    }

    #[test]
    fn pending_owner_resolves_late_or_gives_up() {
        let mut t = Tracker::default();
        t.add(1, uuid(100), 7, None, 0, |_| None);
        t.add(2, uuid(101), 8, None, 0, |_| None);
        t.resolve_owners(5, |id| (id == 7).then(|| uuid(1)));
        assert_eq!(t.pearls[&1].owner, Owner::Known(uuid(1)));
        assert_eq!(t.pearls[&2].owner, Owner::Pending(8));
        t.resolve_owners(OWNER_LOOKUP_TICKS, |_| None);
        assert_eq!(t.pearls[&2].owner, Owner::Unknown);
    }

    #[test]
    fn settles_once_after_delay() {
        let mut t = Tracker::default();
        t.add(1, uuid(100), 7, None, 10, |_| Some(uuid(1)));
        assert!(t.take_settled(10 + SETTLE_TICKS - 1).is_empty());
        assert_eq!(t.take_settled(10 + SETTLE_TICKS), vec![(1, uuid(100))]);
        assert!(t.take_settled(10 + SETTLE_TICKS + 1).is_empty());
    }

    #[test]
    fn retried_until_a_trapdoor_is_found() {
        let mut t = Tracker::default();
        t.add(1, uuid(100), 7, None, 0, |_| Some(uuid(1)));
        t.add(2, uuid(101), 7, None, 0, |_| Some(uuid(1)));
        assert_eq!(t.take_settled(SETTLE_TICKS).len(), 2);
        // no chamber found yet for either; 2 is in one now
        t.set_trapdoor(2, BlockPos::new(0, 65, 0));
        let again = SETTLE_TICKS + SETTLE_RETRY_TICKS;
        assert!(t.take_settled(again - 1).is_empty());
        assert_eq!(t.take_settled(again), vec![(1, uuid(100))]);
        // until it gives up
        assert_eq!(t.take_settled(SETTLE_GIVE_UP_TICKS), vec![(1, uuid(100))]);
        assert!(t.take_settled(SETTLE_GIVE_UP_TICKS + 100).is_empty());
    }

    #[test]
    fn pending_owner_does_not_settle() {
        let mut t = Tracker::default();
        t.add(1, uuid(100), 7, None, 0, |_| None);
        assert!(t.take_settled(SETTLE_TICKS).is_empty());
    }

    #[test]
    fn capped() {
        let mut t = Tracker::default();
        for i in 0..MAX_TRACKED as i32 {
            assert!(t.add(i, uuid(i as u128), 0, None, 0, |_| None));
        }
        assert!(!t.add(-1, uuid(9999), 0, None, 0, |_| None));
        assert_eq!(t.len(), MAX_TRACKED);
        // a new world frees every slot, and old ids mean nothing there
        t.clear();
        assert!(t.remove(1).is_none());
        assert!(t.add(-1, uuid(9999), 0, None, 0, |_| None));
    }

    #[test]
    fn pearls_in_chambers_dont_fill_the_cap() {
        let mut t = Tracker::default();
        for i in 0..MAX_TRACKED as i32 {
            assert!(t.add(i, uuid(i as u128), 0, None, 0, |_| None));
            t.set_trapdoor(i, BlockPos::new(i, 65, 0));
        }
        // a big base: new pearls are still tracked
        assert!(t.add(-1, uuid(9999), 0, None, 0, |_| None));
        for i in MAX_TRACKED as i32..MAX_TRACKED_ALL as i32 - 1 {
            assert!(t.add(i, uuid(i as u128), 0, None, 0, |_| None));
            t.set_trapdoor(i, BlockPos::new(i, 65, 0));
        }
        // but not past the hard cap
        assert_eq!(t.len(), MAX_TRACKED_ALL);
        assert!(!t.add(-2, uuid(99999), 0, None, 0, |_| None));
    }

    /// A column of cells by y, air elsewhere, at x 0 only.
    fn column(cells: &'static [(i32, Cell)]) -> impl Fn(BlockPos) -> Cell {
        move |p: BlockPos| {
            let found = cells.iter().find(|(y, _)| p.x == 0 && p.y == *y);
            found.map_or(Cell::Air, |(_, c)| *c)
        }
    }

    const DRY: Cell = Cell::Trapdoor { waterlogged: false };
    const WET: Cell = Cell::Trapdoor { waterlogged: true };

    #[test]
    fn finds_the_first_trapdoor_above_the_pearl() {
        let pearl = BlockPos::new(0, 64, 0);
        let at = |y| Some(BlockPos::new(0, y, 0));
        // a plain chamber: the pearl in water, the trapdoor in the water's top block
        assert_eq!(
            find_trapdoor(pearl, column(&[(63, Cell::Water), (64, WET)])),
            at(64)
        );
        assert_eq!(
            find_trapdoor(pearl, column(&[(64, Cell::Water), (65, DRY)])),
            at(65)
        );
        assert_eq!(
            find_trapdoor(
                pearl,
                column(&[(64, Cell::Water), (65, Cell::Water), (66, DRY)])
            ),
            at(66)
        );
        // a bubble column counts as water
        let bubbles = column(&[(63, Cell::Water), (64, Cell::Water), (65, DRY)]);
        assert_eq!(find_trapdoor(pearl, bubbles), at(65));
        // too far up
        assert_eq!(
            find_trapdoor(pearl, column(&[(64, Cell::Water), (67, DRY)])),
            None
        );
        // no water: a pearl lying about isn't in a chamber
        assert_eq!(find_trapdoor(pearl, column(&[(65, DRY)])), None);
        // never below the pearl: that's the chamber under this one
        assert_eq!(
            find_trapdoor(pearl, column(&[(64, Cell::Water), (62, WET)])),
            None
        );
        // a solid block hides the chamber above
        let stacked = column(&[(64, Cell::Water), (65, Cell::Solid), (66, WET)]);
        assert_eq!(find_trapdoor(pearl, stacked), None);
        // only the same column counts
        assert_eq!(
            find_trapdoor(pearl, |p| if p.x == 1 { WET } else { Cell::Air }),
            None
        );
    }

    /// An open trapdoor on top to drop pearls through and a waterlogged one
    /// in the water below it: the lower one pulls, even when the pearl bobs
    /// up into the top one's block.
    #[test]
    fn the_lower_of_two_trapdoors_pulls() {
        let two = column(&[
            (-52, Cell::Water),
            (-51, Cell::Water),
            (-50, WET),
            (-49, DRY),
        ]);
        for y in [-51, -50, -49] {
            let pearl = BlockPos::new(0, y, 0);
            assert_eq!(
                find_trapdoor(pearl, &two),
                Some(BlockPos::new(0, -50, 0)),
                "pearl at {y}"
            );
        }
    }

    #[test]
    fn iron_trapdoors_are_skipped() {
        assert!(is_pull_trapdoor(BlockKind::OakTrapdoor));
        assert!(is_pull_trapdoor(BlockKind::CopperTrapdoor));
        assert!(!is_pull_trapdoor(BlockKind::IronTrapdoor));
        assert!(!is_pull_trapdoor(BlockKind::Stone));
    }

    #[test]
    fn mixed_or_unknown_owners_reject() {
        let (a, b) = (Owner::Known(uuid(1)), Owner::Known(uuid(2)));
        assert_eq!(single_owner(&[a, a]), Some(uuid(1)));
        assert_eq!(single_owner(&[a, b]), None);
        assert_eq!(single_owner(&[a, Owner::Unknown]), None);
        assert_eq!(single_owner(&[]), None);
    }

    #[test]
    fn owners_at_trapdoor() {
        let mut t = Tracker::default();
        let td = BlockPos::new(0, 65, 0);
        t.add(1, uuid(100), 7, None, 0, |_| Some(uuid(1)));
        t.add(2, uuid(101), 0, None, 0, |_| None);
        t.add(3, uuid(102), 9, None, 0, |_| Some(uuid(3)));
        t.set_trapdoor(1, td);
        t.set_trapdoor(2, td);
        let mut owners = t.owners_at(td);
        owners.sort_by_key(|o| matches!(o, Owner::Unknown));
        assert_eq!(owners, vec![Owner::Known(uuid(1)), Owner::Unknown]);
    }

    #[test]
    fn adopted_pearl_counts_as_its_owner() {
        let mut t = Tracker::default();
        let td = BlockPos::new(0, 65, 0);
        t.add(1, uuid(100), 0, None, 0, |_| None);
        t.set_trapdoor(1, td);
        t.set_owner(1, uuid(1));
        t.add(2, uuid(101), 7, None, 0, |_| Some(uuid(1)));
        t.set_trapdoor(2, td);
        assert_eq!(single_owner(&t.owners_at(td)), Some(uuid(1)));
    }
}
