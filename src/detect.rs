//! Spotting stasis chambers. Pure logic: the caller feeds it entity ids,
//! ticks and world lookups, so it tests without a server.

use std::collections::{HashMap, HashSet};

use azalea::{
    BlockPos,
    block::{
        BlockState,
        properties::{Open, Waterlogged},
    },
    registry::{
        builtin::BlockKind,
        tags::blocks::{ALL_SIGNS, BANNERS, FENCE_GATES, TRAPDOORS, WOOL_CARPETS},
    },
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
    /// Settled but not saved (its owner is at the pearl limit): it is no
    /// longer looked at, and doesn't count at any trapdoor.
    ignored: bool,
    /// The tick of the last look for its chamber.
    last_try: Option<u64>,
}

impl Pearl {
    /// Still to be looked for in a chamber.
    fn loose(&self) -> bool {
        self.trapdoor.is_none() && !self.ignored
    }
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
            ignored: false,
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
        if pearl.loose() {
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
        self.pending_ids.retain(|&id| {
            let Some(pearl) = self.pearls.get_mut(&id) else {
                return false;
            };
            let Owner::Pending(thrower) = pearl.owner else {
                return false;
            };
            if let Some(uuid) = lookup(thrower) {
                pearl.owner = Owner::Known(uuid);
                false
            } else if tick.saturating_sub(pearl.first_seen) >= OWNER_LOOKUP_TICKS {
                pearl.owner = Owner::Unknown;
                false
            } else {
                true
            }
        });
    }

    /// Whether any pearl is currently tracked.
    pub fn is_empty(&self) -> bool {
        self.pearls.is_empty()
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
        self.loose_ids.retain(|&id| {
            let Some(pearl) = self.pearls.get_mut(&id) else {
                return false;
            };
            let age = tick.saturating_sub(pearl.first_seen);
            if age > SETTLE_GIVE_UP_TICKS {
                pearl.ignored = true;
                return false;
            }
            let pending = matches!(pearl.owner, Owner::Pending(_));
            let due = pearl
                .last_try
                .is_none_or(|t| tick >= t.saturating_add(SETTLE_RETRY_TICKS));
            if (SETTLE_TICKS..=SETTLE_GIVE_UP_TICKS).contains(&age)
                && due
                && pearl.loose()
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
            true
        });
        self.next_scan = next;
        out
    }

    pub fn set_trapdoor(&mut self, id: i32, trapdoor: BlockPos) {
        if let Some(pearl) = self.pearls.get_mut(&id) {
            self.loose_ids.remove(&id);
            pearl.trapdoor = Some(trapdoor);
        }
    }

    /// The pearl settled at a trapdoor but wasn't saved (its owner is at
    /// the pearl limit): take it off the trapdoor, so it isn't counted
    /// among [`Self::owners_at`] when someone else's pearl lands there, and
    /// don't look at it again.
    pub fn ignore(&mut self, id: i32) {
        if let Some(pearl) = self.pearls.get_mut(&id) {
            self.loose_ids.remove(&id);
            pearl.trapdoor = None;
            pearl.ignored = true;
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
    /// A waterlogged block that isn't a trapdoor (a slab, stairs, a fence):
    /// water a pearl can float in, but it hides whatever is above it.
    Waterlogged,
    /// Anything else, an iron trapdoor too: it hides the trigger.
    Solid,
}

/// Blocks a pearl passes through that hold no water of their own: a carpet
/// of moss, string.
const THIN: [BlockKind; 3] = [
    BlockKind::MossCarpet,
    BlockKind::PaleMossCarpet,
    BlockKind::Tripwire,
];

/// What `state` is in a pearl's column. Blocks a pearl goes through (signs,
/// open fence gates, string, carpets, banners) count as what fills them:
/// water when waterlogged, else air.
pub fn column_cell(state: BlockState) -> Cell {
    let kind = BlockKind::from(state);
    match kind {
        BlockKind::Air | BlockKind::CaveAir | BlockKind::VoidAir => return Cell::Air,
        BlockKind::Water
        | BlockKind::BubbleColumn
        | BlockKind::Kelp
        | BlockKind::KelpPlant
        | BlockKind::Seagrass
        | BlockKind::TallSeagrass => return Cell::Water,
        _ => {}
    }
    let waterlogged = state.property::<Waterlogged>().unwrap_or_default();
    if is_pull_trapdoor(kind) {
        return Cell::Trapdoor { waterlogged };
    }
    let open_gate = || FENCE_GATES.contains(&kind) && state.property::<Open>().unwrap_or_default();
    let passable = ALL_SIGNS.contains(&kind)
        || BANNERS.contains(&kind)
        || WOOL_CARPETS.contains(&kind)
        || THIN.contains(&kind)
        || open_gate();
    match (passable, waterlogged) {
        (true, true) => Cell::Water,
        (true, false) => Cell::Air,
        (false, true) => Cell::Waterlogged,
        (false, false) => Cell::Solid,
    }
}

/// The trapdoor to flip for the pearl, as ZenithProxy's Pearl+ finds it:
/// the pearl floats in water (or a bubble column), and its trigger is the
/// first trapdoor at or up to [`COLUMN_RANGE`] blocks above it, with only
/// air or water in between. Never one below the pearl, nor one past a
/// solid block, which belong to other chambers in a stacked wall.
///
/// A chamber with two trapdoors has an open one on top that pearls drop
/// through and a waterlogged one in the water, which pulls: the lower one.
/// A pearl bobbing up out of the water, into the top one's block or into
/// the air above a single waterlogged trapdoor, still gets the one below.
pub fn find_trapdoor(pearl: BlockPos, cell: impl Fn(BlockPos) -> Cell) -> Option<BlockPos> {
    let wet = |c: Cell| {
        matches!(
            c,
            Cell::Water | Cell::Waterlogged | Cell::Trapdoor { waterlogged: true }
        )
    };
    let (at, below) = (cell(pearl), cell(pearl.down(1)));
    if !wet(at) && !wet(below) {
        return None;
    }
    // the pearl is above its water: the trapdoor holding that water is the
    // trigger, not one further up (in water, the one below is another
    // chamber's)
    let above_water = matches!(at, Cell::Air | Cell::Trapdoor { waterlogged: false });
    if above_water && below == (Cell::Trapdoor { waterlogged: true }) {
        return Some(pearl.down(1));
    }
    for dy in 0..=COLUMN_RANGE {
        let pos = pearl.up(dy);
        match if dy == 0 { at } else { cell(pos) } {
            Cell::Trapdoor { .. } => return Some(pos),
            Cell::Air | Cell::Water => {}
            // the pearl floats inside its own waterlogged block
            Cell::Waterlogged if dy == 0 => {}
            Cell::Waterlogged | Cell::Solid => return None,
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
            .filter(|(_, p)| p.loose())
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

    /// A pearl that bobbed out of the water into the air right above a
    /// single waterlogged trapdoor: that trapdoor, not a dry one further up
    /// (and no trapdoor at all used to be found without one).
    #[test]
    fn a_pearl_in_the_air_above_a_waterlogged_trapdoor_gets_it() {
        let pearl = BlockPos::new(0, 65, 0);
        let below = Some(BlockPos::new(0, 64, 0));
        let single = column(&[(63, Cell::Water), (64, WET)]);
        assert_eq!(find_trapdoor(pearl, single), below);
        // with a dry trapdoor two blocks up, still the wet one below
        let lid = column(&[(63, Cell::Water), (64, WET), (67, DRY)]);
        assert_eq!(find_trapdoor(pearl, lid), below);
        // in water above a waterlogged trapdoor: that one is the chamber
        // underneath, the pearl's own trigger is above it
        let stacked = column(&[(64, WET), (65, Cell::Water), (66, DRY)]);
        assert_eq!(find_trapdoor(pearl, stacked), Some(BlockPos::new(0, 66, 0)));
        // air above a dry trapdoor is no chamber
        assert_eq!(find_trapdoor(pearl, column(&[(64, DRY)])), None);
    }

    /// A waterlogged slab or fence is water to float in, and a lid for
    /// whatever is above it.
    #[test]
    fn waterlogged_blocks_hold_the_pearl_and_hide_what_is_above() {
        let pearl = BlockPos::new(0, 64, 0);
        let inside = column(&[(64, Cell::Waterlogged), (65, DRY)]);
        assert_eq!(find_trapdoor(pearl, inside), Some(BlockPos::new(0, 65, 0)));
        let on_top = column(&[(63, Cell::Waterlogged), (65, DRY)]);
        assert_eq!(find_trapdoor(pearl, on_top), Some(BlockPos::new(0, 65, 0)));
        let lid = column(&[(64, Cell::Water), (65, Cell::Waterlogged), (66, DRY)]);
        assert_eq!(find_trapdoor(pearl, lid), None);
    }

    #[test]
    fn column_cells_of_real_blocks() {
        use azalea::block::blocks;
        let cell = |b: BlockState| column_cell(b);
        assert_eq!(cell(BlockKind::Air.into()), Cell::Air);
        assert_eq!(cell(BlockKind::Water.into()), Cell::Water);
        assert_eq!(cell(BlockKind::BubbleColumn.into()), Cell::Water);
        assert_eq!(cell(BlockKind::Stone.into()), Cell::Solid);
        assert_eq!(cell(BlockKind::IronTrapdoor.into()), Cell::Solid);
        // signs: air, or water when waterlogged (standing, wall, hanging)
        let sign = |waterlogged| blocks::OakSign {
            waterlogged,
            ..Default::default()
        };
        assert_eq!(cell(sign(false).into()), Cell::Air);
        assert_eq!(cell(sign(true).into()), Cell::Water);
        let wall_sign = blocks::BirchWallSign {
            waterlogged: true,
            ..Default::default()
        };
        assert_eq!(cell(wall_sign.into()), Cell::Water);
        let hanging = blocks::OakHangingSign {
            waterlogged: false,
            ..Default::default()
        };
        assert_eq!(cell(hanging.into()), Cell::Air);
        // a fence gate only when it's open
        let gate = |open| blocks::OakFenceGate {
            open,
            ..Default::default()
        };
        assert_eq!(cell(gate(true).into()), Cell::Air);
        assert_eq!(cell(gate(false).into()), Cell::Solid);
        // string, carpets, banners
        for kind in [
            BlockKind::Tripwire,
            BlockKind::WhiteCarpet,
            BlockKind::MossCarpet,
            BlockKind::RedBanner,
            BlockKind::BlackWallBanner,
        ] {
            assert_eq!(cell(kind.into()), Cell::Air, "{kind:?}");
        }
        // other waterlogged blocks hold water but aren't passed through
        let slab = blocks::OakSlab {
            waterlogged: true,
            ..Default::default()
        };
        assert_eq!(cell(slab.into()), Cell::Waterlogged);
        let dry_slab = blocks::OakSlab {
            waterlogged: false,
            ..Default::default()
        };
        assert_eq!(cell(dry_slab.into()), Cell::Solid);
        // trapdoors, dry and waterlogged
        let trapdoor = |waterlogged| blocks::OakTrapdoor {
            waterlogged,
            ..Default::default()
        };
        assert_eq!(cell(trapdoor(true).into()), WET);
        assert_eq!(cell(trapdoor(false).into()), DRY);
    }

    /// A pearl that settled but wasn't saved (the pearl limit) no longer
    /// counts at its trapdoor, and isn't looked at again.
    #[test]
    fn an_ignored_pearl_leaves_its_trapdoor() {
        let mut t = Tracker::default();
        let td = BlockPos::new(0, 65, 0);
        t.add(1, uuid(100), 7, None, 0, |_| Some(uuid(1)));
        t.add(2, uuid(101), 8, None, 0, |_| Some(uuid(2)));
        t.set_trapdoor(1, td);
        t.ignore(1);
        counts_hold(&t);
        assert!(t.owners_at(td).is_empty());
        // someone else's pearl there is theirs alone
        t.set_trapdoor(2, td);
        assert_eq!(single_owner(&t.owners_at(td)), Some(uuid(2)));
        assert!(t.take_settled(SETTLE_TICKS).is_empty(), "not retried");
        t.ignore(99);
        counts_hold(&t);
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

    #[test]
    fn expired_loose_pearls_are_pruned_from_loose_ids() {
        let mut t = Tracker::default();
        assert!(t.is_empty());
        t.add(1, uuid(100), 7, None, 10, |_| Some(uuid(1)));
        assert!(!t.is_empty());
        assert_eq!(t.loose_ids.len(), 1);
        assert!(t.take_settled(10 + SETTLE_GIVE_UP_TICKS + 1).is_empty());
        assert!(t.loose_ids.is_empty());
        assert_eq!(t.next_scan, u64::MAX);
        counts_hold(&t);
    }

    #[test]
    fn pending_pearl_waits_past_settle_ticks_then_resolves() {
        let mut t = Tracker::default();
        t.add(1, uuid(100), 7, None, 0, |_| None);
        assert!(t.take_settled(SETTLE_TICKS).is_empty());
        assert_eq!(t.next_scan, SETTLE_TICKS + 1);
        t.resolve_owners(SETTLE_TICKS + 1, |id| (id == 7).then_some(uuid(1)));
        assert_eq!(t.take_settled(SETTLE_TICKS + 1), vec![(1, uuid(100))]);
        counts_hold(&t);
    }

    #[test]
    fn re_adding_existing_id_keeps_counts_consistent() {
        let mut t = Tracker::default();
        t.add(1, uuid(100), 7, None, 0, |_| None);
        t.set_trapdoor(1, BlockPos::new(0, 65, 0));
        t.add(1, uuid(101), 8, None, 5, |_| Some(uuid(2)));
        counts_hold(&t);
        assert_eq!(t.len(), 1);
        assert_eq!(t.pending_ids.len(), 0);
        assert_eq!(t.loose_ids.len(), 1);
    }
}
