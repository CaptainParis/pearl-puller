//! The known chambers, persisted to a JSON file.

use std::{
    fs::{self, File},
    io::{self, Write},
    path::PathBuf,
};

use azalea::BlockPos;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The bot must be this close to a chamber for the server's removal of its
/// pearl to count. Further away, the removal may only mean the pearl left
/// our entity tracking range (Spigot and Paper track misc entities to 32
/// blocks by default).
pub const NEAR_DISTANCE: f64 = 16.;
/// Ticks between a pearl's removal and the decision to drop its chamber.
/// Since 1.21.2 a pearl is also removed when its owner logs out (it comes
/// back when they log in); the tab-list removal follows within the same
/// tick, so by then we can tell the two apart.
pub const REMOVAL_CONFIRM_TICKS: u64 = 20;
/// The dimension of a chamber saved before chambers had one.
pub const DEFAULT_DIMENSION: &str = "minecraft:overworld";

/// A chamber is forgotten when its trapdoor is no longer a pullable
/// trapdoor, when the server removes its pearl while the bot is near and the
/// owner stays online, or when its owner says `forget`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Chamber {
    /// Where the pearl was when it settled.
    pub pos: BlockPos,
    pub trapdoor: BlockPos,
    pub owner: Uuid,
    pub pearl_uuid: Uuid,
    pub label: Option<String>,
    /// The owner's name when last seen in the tab list (for the overlay and
    /// `/pp chambers`; they may be offline later).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_name: Option<String>,
    /// Unix seconds when this pearl was first registered here.
    pub seen_at: u64,
    /// The dimension it's in, like `minecraft:overworld`. `None` (older
    /// files) counts as the overworld.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dimension: Option<String>,
    /// Tick when the server removed the pearl near us, not yet confirmed.
    #[serde(skip)]
    pub removed_at: Option<u64>,
}

impl Chamber {
    /// The dimension in a word: overworld, nether, end (any other name
    /// without its namespace).
    pub fn dimension_tag(&self) -> &str {
        match self.dimension() {
            "minecraft:overworld" => "overworld",
            "minecraft:the_nether" => "nether",
            "minecraft:the_end" => "end",
            other => other.split_once(':').map_or(other, |(_, n)| n),
        }
    }

    /// Whether this is the chamber at `trapdoor` in `dimension` (see
    /// [`Self::in_dimension`]).
    pub fn is_at(&self, trapdoor: BlockPos, dimension: Option<&str>) -> bool {
        self.trapdoor == trapdoor && self.in_dimension(dimension)
    }

    /// The dimension this chamber is in: one saved before chambers had a
    /// dimension is in the overworld, as [`Registry::sweep`] takes it.
    pub fn dimension(&self) -> &str {
        self.dimension.as_deref().unwrap_or(DEFAULT_DIMENSION)
    }

    /// Whether this chamber is in `dimension`. `None` asks for any (the
    /// bot's own dimension isn't known).
    pub fn in_dimension(&self, dimension: Option<&str>) -> bool {
        dimension.is_none_or(|d| self.dimension() == d)
    }
}

/// Labels kept for pearls that were used up, at most this many.
const USED_LABELS_CAP: usize = 256;
/// Chambers dropped because their pearl went, kept in case it comes back,
/// at most this many.
const GONE_CAP: usize = 64;

/// The label a used-up chamber had. The dimension is part of the key: the
/// same coordinates in another world are another chamber.
struct UsedLabel {
    owner: Uuid,
    trapdoor: BlockPos,
    dimension: String,
    label: String,
}

impl UsedLabel {
    /// Whether this is the label of `c`'s chamber and owner.
    fn is_of(&self, c: &Chamber) -> bool {
        self.owner == c.owner && self.trapdoor == c.trapdoor && self.dimension == c.dimension()
    }
}

#[derive(Default)]
pub struct Registry {
    pub chambers: Vec<Chamber>,
    path: PathBuf,
    dirty: bool,
    /// Labels of chambers whose pearl was used, so a pearl thrown back into
    /// the same chamber gets its label back. In memory only, oldest dropped
    /// first.
    used_labels: std::collections::VecDeque<UsedLabel>,
    /// Chambers the sweep dropped because their pearl was removed while the
    /// owner looked online. A logout the server reports late (the tab list
    /// lags behind the pearl's removal) looks the same; when the pearl shows
    /// up again, [`Self::pearl_back`] restores its chamber. In memory only,
    /// oldest dropped first.
    gone: std::collections::VecDeque<Chamber>,
}

impl Registry {
    /// Load the file. A missing file is an empty registry; an unreadable or
    /// corrupt one is an error, so we never overwrite it with nothing.
    pub fn load(path: PathBuf) -> io::Result<Self> {
        let chambers = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        Ok(Self {
            chambers,
            path,
            ..Self::default()
        })
    }

    /// Write the file if anything changed (see [`Save::write`]); a failed
    /// write leaves it dirty.
    #[cfg(test)]
    pub fn save_if_dirty(&mut self) -> io::Result<()> {
        let Some(save) = self.take_save()? else {
            return Ok(());
        };
        save.write().inspect_err(|_| self.dirty = true)
    }

    /// The file's new contents if anything changed (then no longer dirty),
    /// so the slow write can happen without holding the registry.
    pub fn take_save(&mut self) -> io::Result<Option<Save>> {
        if !self.dirty {
            return Ok(None);
        }
        let bytes = serde_json::to_vec_pretty(&self.chambers)?;
        self.dirty = false;
        Ok(Some(Save {
            path: self.path.clone(),
            bytes,
        }))
    }

    /// A [`Save`] failed: write again next time.
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Remember `owner`'s name on their chambers (seen in the tab list).
    pub fn set_owner_name(&mut self, owner: Uuid, name: &str) {
        for c in self.chambers.iter_mut().filter(|c| c.owner == owner) {
            if c.owner_name.as_deref() != Some(name) {
                c.owner_name = Some(name.to_owned());
                self.dirty = true;
            }
        }
    }

    /// Add or refresh the chamber at `c.trapdoor`. A chamber that keeps its
    /// owner keeps its label. Only real changes mark the file dirty. True if
    /// a pearl was saved: the chamber is new or holds a new pearl.
    pub fn upsert(&mut self, mut c: Chamber) -> bool {
        // the same pearl saved under another trapdoor (the chamber got a
        // second trapdoor since) is this chamber now, label and all
        if !c.pearl_uuid.is_nil()
            && let Some(i) = self
                .chambers
                .iter()
                .position(|old| old.pearl_uuid == c.pearl_uuid && old.trapdoor != c.trapdoor)
        {
            let old = self.chambers.remove(i);
            if old.owner == c.owner {
                if c.label.is_none() {
                    c.label = old.label;
                }
                if c.owner_name.is_none() {
                    c.owner_name = old.owner_name;
                }
            }
            self.dirty = true;
        }
        let dimension = c.dimension().to_owned();
        match self
            .chambers
            .iter_mut()
            .find(|old| old.is_at(c.trapdoor, Some(&dimension)))
        {
            Some(old) if old.owner == c.owner && old.pearl_uuid == c.pearl_uuid => {
                if c.owner_name.is_some() && old.owner_name != c.owner_name {
                    old.owner_name = c.owner_name;
                    self.dirty = true;
                }
                if old.pos != c.pos {
                    old.pos = c.pos;
                    self.dirty = true;
                }
                if c.dimension.is_some() && old.dimension != c.dimension {
                    old.dimension = c.dimension;
                    self.dirty = true;
                }
                false
            }
            Some(old) => {
                if old.owner == c.owner {
                    if c.label.is_none() {
                        c.label = old.label.take();
                    }
                    if c.owner_name.is_none() {
                        c.owner_name = old.owner_name.take();
                    }
                }
                *old = c;
                self.dirty = true;
                true
            }
            None => {
                if c.label.is_none() {
                    let i = self.used_labels.iter().position(|u| u.is_of(&c));
                    c.label = i.and_then(|i| self.used_labels.remove(i)).map(|u| u.label);
                }
                self.chambers.push(c);
                self.dirty = true;
                true
            }
        }
    }

    /// The pearl at `trapdoor` was pulled: drop the chamber, keeping its
    /// label for the owner's next pearl there.
    pub fn used(&mut self, trapdoor: BlockPos, dimension: Option<&str>) -> Option<Chamber> {
        let c = self.remove_trapdoor(trapdoor, dimension)?;
        remember_label(&mut self.used_labels, &c);
        // a pull that saw a late-reported logout as a pull: the pearl comes
        // back (a really used pearl never does)
        keep_gone(&mut self.gone, &c);
        Some(c)
    }

    /// Drop the chamber at `trapdoor` in `dimension` (see [`Chamber::is_at`]).
    pub fn remove_trapdoor(
        &mut self,
        trapdoor: BlockPos,
        dimension: Option<&str>,
    ) -> Option<Chamber> {
        let i = self
            .chambers
            .iter()
            .position(|c| c.is_at(trapdoor, dimension))?;
        self.dirty = true;
        Some(self.chambers.remove(i))
    }

    /// An imported chamber (from another bot, by the installer) has no pearl
    /// UUID yet (nil). When the only pearl seen at its trapdoor has no known
    /// thrower, it's that chamber's pearl: record it and return the owner.
    pub fn adopt(
        &mut self,
        trapdoor: BlockPos,
        dimension: Option<&str>,
        pearl: Uuid,
        pos: BlockPos,
    ) -> Option<Uuid> {
        let mut target = None;
        for (i, c) in self.chambers.iter().enumerate() {
            if c.pearl_uuid == pearl {
                return None;
            }
            if target.is_none() && c.is_at(trapdoor, dimension) && c.pearl_uuid.is_nil() {
                target = Some(i);
            }
        }
        let c = &mut self.chambers[target?];
        c.pearl_uuid = pearl;
        c.pos = pos;
        self.dirty = true;
        Some(c.owner)
    }

    /// A pearl came into view that belonged to a chamber the sweep dropped:
    /// it wasn't used after all (a late-reported logout). Restore the
    /// chamber, unless another one took its trapdoor meanwhile. Returns it.
    pub fn pearl_back(&mut self, pearl: Uuid) -> Option<&Chamber> {
        let i = self.gone.iter().position(|c| c.pearl_uuid == pearl)?;
        let c = self.gone.remove(i)?;
        if self
            .chambers
            .iter()
            .any(|o| o.pearl_uuid == pearl || o.is_at(c.trapdoor, Some(c.dimension())))
        {
            return None;
        }
        self.used_labels.retain(|u| !u.is_of(&c));
        self.dirty = true;
        self.chambers.push(c);
        self.chambers.last()
    }

    /// Forget removals not confirmed yet: the bot left that world, so it
    /// can't tell any more whether those pearls went.
    pub fn clear_removals(&mut self) {
        for c in &mut self.chambers {
            c.removed_at = None;
        }
    }

    /// The pearl is back in view, so an unconfirmed removal was not the end.
    pub fn pearl_seen(&mut self, pearl: Uuid) {
        if let Some(c) = self.chambers.iter_mut().find(|c| c.pearl_uuid == pearl) {
            c.removed_at = None;
        }
    }

    /// The server sent `RemoveEntities` for this pearl. Only counts if the
    /// bot is near its chamber; [`Self::sweep`] decides later.
    pub fn pearl_removed(&mut self, pearl: Uuid, tick: u64, near: impl Fn(&Chamber) -> bool) {
        if let Some(c) = self.chambers.iter_mut().find(|c| c.pearl_uuid == pearl)
            && near(c)
        {
            c.removed_at.get_or_insert(tick);
        }
    }

    /// Drop chambers in `dimension` whose trapdoor is gone, or whose pearl was removed long ago with owner online.
    /// `trapdoor_ok`: `None` (chunk unloaded) keeps the chamber; only `Some(false)` drops it.
    /// The chamber at `running` (the running job's trapdoor) is left alone:
    /// its pull decides what became of it, and reports it once.
    pub fn sweep(
        &mut self,
        tick: u64,
        (dimension, running): (&str, Option<BlockPos>),
        trapdoor_ok: impl Fn(BlockPos) -> Option<bool>,
        owner_online: impl Fn(Uuid) -> bool,
    ) -> Vec<Chamber> {
        let mut removed = Vec::new();
        let used = &mut self.used_labels;
        let gone = &mut self.gone;
        self.chambers.retain_mut(|c| {
            if c.dimension() != dimension || running == Some(c.trapdoor) {
                return true;
            }
            let confirmed = c.removed_at.filter(|t| tick >= t + REMOVAL_CONFIRM_TICKS);
            let broken = trapdoor_ok(c.trapdoor) == Some(false);
            if broken || (confirmed.is_some() && owner_online(c.owner)) {
                if broken {
                    c.removed_at = None;
                } else {
                    remember_label(used, c);
                    keep_gone(gone, c);
                }
                removed.push(c.clone());
                return false;
            }
            if confirmed.is_some() {
                c.removed_at = None;
            }
            true
        });
        self.dirty |= !removed.is_empty();
        removed
    }

    /// The owner's `forget [label]`: drop the chamber a `pull` with the same
    /// label would pick. Only ever the sender's own, in the bot's
    /// `dimension`.
    pub fn forget(
        &mut self,
        owner: Uuid,
        label: Option<&str>,
        from: BlockPos,
        dimension: Option<&str>,
    ) -> Option<Chamber> {
        let i = self.choose_idx(owner, label, from, dimension)?;
        self.dirty = true;
        Some(self.chambers.remove(i))
    }

    /// Pick the owner's nearest chamber in `dimension` (the bot's: it can
    /// only pull where it stands), among those with that label if a label
    /// is given. One whose pearl was just seen go comes last.
    pub fn choose(
        &self,
        owner: Uuid,
        label: Option<&str>,
        from: BlockPos,
        dimension: Option<&str>,
    ) -> Option<&Chamber> {
        self.choose_idx(owner, label, from, dimension)
            .map(|i| &self.chambers[i])
    }

    fn choose_idx(
        &self,
        owner: Uuid,
        label: Option<&str>,
        from: BlockPos,
        dimension: Option<&str>,
    ) -> Option<usize> {
        let label_ok = |c: &Chamber| {
            label.is_none_or(|want| {
                c.label
                    .as_deref()
                    .is_some_and(|l| l.eq_ignore_ascii_case(want))
            })
        };
        self.chambers
            .iter()
            .enumerate()
            .filter(|(_, c)| c.owner == owner && c.in_dimension(dimension) && label_ok(c))
            .min_by_key(|(_, c)| (c.removed_at.is_some(), dist2(c.trapdoor, from)))
            .map(|(i, _)| i)
    }

    /// Chamber a pull picks: `choose`, falling back to nearest for an unknown label.
    pub fn choose_to_pull(
        &self,
        owner: Uuid,
        label: Option<&str>,
        from: BlockPos,
        dimension: Option<&str>,
    ) -> Option<&Chamber> {
        self.choose(owner, label, from, dimension)
            .or_else(|| self.choose(owner, None, from, dimension))
    }

    /// How many chambers `owner` has in `dimension`.
    pub fn count_in(&self, owner: Uuid, dimension: Option<&str>) -> usize {
        self.chambers
            .iter()
            .filter(|c| c.owner == owner && c.in_dimension(dimension))
            .count()
    }

    /// Whether `owner` has a chamber in any dimension.
    pub fn owns_any(&self, owner: Uuid) -> bool {
        self.chambers.iter().any(|c| c.owner == owner)
    }

    /// Plan a backup of the chambers before clearing them (`chambers.json.bak-<unix time>`,
    /// never overwriting an existing backup). Returns `None` if there are no chambers.
    pub fn backup_plan(&self, now: u64) -> io::Result<Option<(PathBuf, Vec<u8>)>> {
        if self.chambers.is_empty() {
            return Ok(None);
        }
        let mut path = self.path.with_extension(format!("json.bak-{now}"));
        let mut n = 1u32;
        while path.exists() {
            path = self.path.with_extension(format!("json.bak-{now}-{n}"));
            n += 1;
        }
        let bytes = serde_json::to_vec_pretty(&self.chambers).map_err(io::Error::other)?;
        Ok(Some((path, bytes)))
    }

    /// Clear every chamber and pending label/removal state.
    pub fn clear_all(&mut self) {
        self.chambers.clear();
        self.used_labels.clear();
        self.gone.clear();
        self.dirty = true;
    }

    /// Forget every chamber (a new station). The chambers are written to a
    /// backup first (`chambers.json.bak-<unix time>`, never overwritten), so
    /// a reset can be undone by putting it back. The backup's name, if any.
    #[cfg(test)]
    pub fn reset(&mut self, now: u64) -> io::Result<Option<PathBuf>> {
        let backup = self.backup_plan(now)?;
        let path = backup.as_ref().map(|(p, _)| p.clone());
        if let Some((b, bytes)) = backup {
            write_private(&b, &bytes)?;
        }
        self.clear_all();
        Ok(path)
    }

    /// Label the owner's newest chamber in `dimension`. Fails if the label
    /// isn't one the API takes ([`valid_label`]) or the owner has none there.
    pub fn set_label(
        &mut self,
        owner: Uuid,
        label: &str,
        dimension: Option<&str>,
    ) -> Result<(), LabelError> {
        if !valid_label(label) {
            return Err(LabelError::Invalid);
        }
        let newest = self
            .chambers
            .iter_mut()
            .filter(|c| c.owner == owner && c.in_dimension(dimension))
            .max_by_key(|c| c.seen_at);
        let Some(c) = newest else {
            return Err(LabelError::NoChamber);
        };
        c.label = Some(label.to_owned());
        self.dirty = true;
        Ok(())
    }
}

#[derive(Debug, PartialEq)]
pub enum LabelError {
    Invalid,
    NoChamber,
}

/// A label the API can pass in a URL: 1 to 32 of letters, digits, `_`, `-`.
pub fn valid_label(l: &str) -> bool {
    (1..=32).contains(&l.len())
        && l.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

/// The chambers file's contents, to write with [`Save::write`].
pub struct Save {
    path: PathBuf,
    bytes: Vec<u8>,
}

impl Save {
    /// Write to a synced temp file, rename it over the old one, then sync
    /// the directory, so a crash leaves either the old file or the new one.
    /// Owner-only (it holds coordinates), from the moment it is created.
    /// The file's folder (`data/chambers.json`) is made if it's missing.
    pub fn write(&self) -> io::Result<()> {
        write_private(&self.path, &self.bytes)
    }
}

/// Write `bytes` to `path` atomically (a temp file, synced, renamed), never
/// readable by others: the files hold coordinates.
pub fn write_private(path: &std::path::Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty());
    if let Some(dir) = dir {
        fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // never readable by others, not even before the first byte
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    let cleanup = crate::act::OnDrop::new(|| {
        let _ = fs::remove_file(&tmp);
    });
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // also a temp file left over from before, with other modes
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&tmp, path)?;
    cleanup.disarm();
    File::open(dir.unwrap_or(".".as_ref()))?.sync_all()
}

/// Keep a used chamber's label (the chamber stays, a new pearl may come).
fn remember_label(used: &mut std::collections::VecDeque<UsedLabel>, c: &Chamber) {
    let Some(label) = &c.label else { return };
    used.retain(|u| !u.is_of(c));
    if used.len() >= USED_LABELS_CAP {
        used.pop_front();
    }
    used.push_back(UsedLabel {
        owner: c.owner,
        trapdoor: c.trapdoor,
        dimension: c.dimension().to_owned(),
        label: label.clone(),
    });
}

/// Keep a dropped chamber for [`Registry::pearl_back`].
fn keep_gone(gone: &mut std::collections::VecDeque<Chamber>, c: &Chamber) {
    // an imported chamber with no pearl seen yet: nothing to come back
    if c.pearl_uuid.is_nil() {
        return;
    }
    gone.retain(|g| g.pearl_uuid != c.pearl_uuid);
    if gone.len() >= GONE_CAP {
        gone.pop_front();
    }
    gone.push_back(Chamber {
        removed_at: None,
        ..c.clone()
    });
}

fn dist2(a: BlockPos, b: BlockPos) -> u128 {
    let d = |a: i32, b: i32| u128::from(a.abs_diff(b)).pow(2);
    d(a.x, b.x) + d(a.y, b.y) + d(a.z, b.z)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chamber(x: i32, owner: u128, pearl: u128) -> Chamber {
        Chamber {
            pos: BlockPos::new(x, 64, 0),
            trapdoor: BlockPos::new(x, 65, 0),
            owner: Uuid::from_u128(owner),
            pearl_uuid: Uuid::from_u128(pearl),
            label: None,
            owner_name: None,
            seen_at: x as u64,
            dimension: None,
            removed_at: None,
        }
    }

    impl Registry {
        fn sweep_ow(
            &mut self,
            tick: u64,
            trapdoor_ok: impl Fn(BlockPos) -> Option<bool>,
            owner_online: impl Fn(Uuid) -> bool,
        ) -> Vec<Chamber> {
            self.sweep(tick, (DEFAULT_DIMENSION, None), trapdoor_ok, owner_online)
        }
    }

    fn registry(name: &str) -> Registry {
        let dir =
            std::env::temp_dir().join(format!("pearl_puller_test_{}_{name}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("chambers.json");
        let _ = fs::remove_file(&path);
        Registry::load(path).unwrap()
    }

    #[test]
    fn a_legacy_chamber_is_in_the_overworld_only() {
        let mut r = registry("legacy_dim");
        let mut nether = chamber(0, 1, 100);
        nether.dimension = Some("minecraft:the_nether".to_owned());
        r.upsert(nether);
        // the same coordinates in the overworld, saved before dimensions
        assert!(r.upsert(chamber(0, 2, 200)));
        assert_eq!(r.chambers.len(), 2);
    }

    #[test]
    fn leaving_the_world_forgets_unconfirmed_removals() {
        let mut r = registry("clear_removals");
        let mut c = chamber(0, 1, 100);
        c.removed_at = Some(5);
        r.chambers.push(c);
        r.clear_removals();
        assert!(r.chambers[0].removed_at.is_none());
        assert!(r.sweep_ow(1000, |_| Some(true), |_| true).is_empty());
    }

    #[test]
    fn corrupt_file_refuses_to_load() {
        let r = registry("corrupt");
        fs::write(&r.path, b"[{\"pos\": oops").unwrap();
        assert!(Registry::load(r.path.clone()).is_err());
        // and it is left alone
        assert_eq!(fs::read(&r.path).unwrap(), b"[{\"pos\": oops");
    }

    #[test]
    fn persists_only_on_change() {
        let mut r = registry("persist");
        r.upsert(chamber(0, 1, 100));
        r.save_if_dirty().unwrap();
        let written = fs::metadata(&r.path).unwrap().modified().unwrap();
        // the same pearl seen again is not a change
        r.upsert(chamber(0, 1, 100));
        assert!(!r.dirty);
        let loaded = Registry::load(r.path.clone()).unwrap();
        assert_eq!(loaded.chambers, r.chambers);
        assert_eq!(fs::metadata(&r.path).unwrap().modified().unwrap(), written);
        assert!(!r.path.with_extension("json.tmp").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&r.path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "owner only");
        }
    }

    /// The contents are taken under the lock and written after it; a write
    /// that fails leaves the registry dirty, so the next sweep tries again.
    #[test]
    fn a_failed_save_is_tried_again() {
        let mut r = registry("retry");
        r.upsert(chamber(0, 1, 100));
        let save = r.take_save().unwrap().expect("dirty");
        assert!(!r.dirty && r.take_save().unwrap().is_none());
        save.write().unwrap();
        assert_eq!(Registry::load(r.path.clone()).unwrap().chambers, r.chambers);
        r.upsert(chamber(1, 1, 101));
        let good = r.path.clone();
        // a folder that can't be made: the chambers file is in its way
        r.path = good.join("chambers.json");
        assert!(r.save_if_dirty().is_err());
        assert!(r.dirty, "kept for the next try");
        r.path = good;
        r.save_if_dirty().unwrap();
        assert_eq!(Registry::load(r.path.clone()).unwrap().chambers.len(), 2);
    }

    /// The chambers file may sit in a folder of its own that doesn't exist
    /// yet (`"chambers_file": "data/chambers.json"`).
    #[test]
    fn a_nested_chambers_file_gets_its_folder() {
        let mut r = registry("nested");
        let root = r.path.parent().unwrap().join("nested_root");
        let _ = fs::remove_dir_all(&root);
        r.path = root.join("data").join("chambers.json");
        r.upsert(chamber(0, 1, 100));
        r.save_if_dirty().unwrap();
        assert_eq!(Registry::load(r.path.clone()).unwrap().chambers, r.chambers);
        assert!(!r.path.with_extension("json.tmp").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&r.path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "owner only");
        }
        // a temp file left over with other modes is tightened, not kept
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let tmp = r.path.with_extension("json.tmp");
            fs::write(&tmp, b"old").unwrap();
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644)).unwrap();
            r.upsert(chamber(1, 1, 101));
            r.save_if_dirty().unwrap();
            let mode = fs::metadata(&r.path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn same_pearl_at_another_trapdoor_moves_the_chamber() {
        let mut r = registry("moved");
        r.upsert(chamber(0, 1, 100));
        r.save_if_dirty().unwrap();
        let mut moved = chamber(0, 1, 100);
        moved.trapdoor = moved.trapdoor.down(1);
        r.upsert(moved.clone());
        assert_eq!(r.chambers, [moved]);
        assert!(r.dirty);
    }

    /// The chamber keeps its name when its pearl is found under another
    /// trapdoor; someone else's pearl there doesn't inherit it.
    #[test]
    fn a_moved_chamber_keeps_its_label() {
        let mut r = registry("moved_label");
        let me = Uuid::from_u128(1);
        r.upsert(chamber(0, 1, 100));
        assert_eq!(r.set_label(me, "base", None), Ok(()));
        let mut moved = chamber(0, 1, 100);
        moved.trapdoor = moved.trapdoor.down(1);
        assert!(r.upsert(moved));
        assert_eq!(r.chambers.len(), 1);
        assert_eq!(r.chambers[0].label.as_deref(), Some("base"));
        // a label given with the new sighting wins
        let mut again = chamber(0, 1, 100);
        again.label = Some("new".into());
        r.upsert(again);
        assert_eq!(r.chambers[0].label.as_deref(), Some("new"));
    }

    #[test]
    fn an_unknown_label_pulls_the_nearest_own_chamber() {
        let mut r = registry("only");
        let a = Uuid::from_u128(1);
        r.upsert(chamber(0, 1, 100));
        let from = BlockPos::new(0, 0, 0);
        assert!(
            r.choose_to_pull(a, Some("crewbase"), from, None).is_some(),
            "only one, unnamed"
        );
        assert!(
            r.choose(a, Some("crewbase"), from, None).is_none(),
            "forget stays strict"
        );
        r.upsert(chamber(5, 1, 101));
        let x = |c: Option<&Chamber>| c.map(|c| c.trapdoor.x);
        assert_eq!(
            x(r.choose_to_pull(a, Some("pls"), from, None)),
            Some(0),
            "two: nearest"
        );
        let far = BlockPos::new(5, 0, 0);
        assert_eq!(x(r.choose_to_pull(a, Some("pls"), far, None)), Some(5));
        let mut r = registry("named");
        r.upsert(chamber(0, 1, 100));
        r.upsert(chamber(5, 1, 101));
        assert_eq!(r.set_label(a, "base", None), Ok(()));
        assert_eq!(
            x(r.choose_to_pull(a, Some("BASE"), from, None)),
            Some(5),
            "the label wins"
        );
        let crew = x(r.choose_to_pull(a, Some("crewbase"), from, None));
        assert_eq!(crew, Some(0), "named otherwise");
        let mut r = registry("shared");
        r.upsert(chamber(0, 1, 100));
        r.upsert(chamber(7, 2, 101));
        assert_eq!(r.set_label(Uuid::from_u128(2), "crewbase", None), Ok(()));
        assert_eq!(
            x(r.choose_to_pull(a, Some("crewbase"), from, None)),
            Some(0),
            "someone else's crewbase: a gets their own pearl"
        );
        assert_eq!(
            x(r.choose_to_pull(Uuid::from_u128(2), Some("crewbase"), from, None)),
            Some(7)
        );
        assert!(
            r.choose_to_pull(Uuid::from_u128(3), Some("crewbase"), from, None)
                .is_none()
        );
    }

    #[test]
    fn new_pearl_same_owner_keeps_label() {
        let mut r = registry("label");
        assert!(r.upsert(chamber(0, 1, 100)), "new chamber");
        assert_eq!(r.set_label(Uuid::from_u128(1), "base", None), Ok(()));
        assert!(r.upsert(chamber(0, 1, 101)), "same owner, new pearl");
        assert!(!r.upsert(chamber(0, 1, 101)), "seen again");
        assert_eq!(r.chambers[0].label.as_deref(), Some("base"));
        assert!(r.upsert(chamber(0, 2, 102)), "new owner");
        assert_eq!(r.chambers[0].label, None);
    }

    #[test]
    fn choice_keeps_to_the_bots_dimension() {
        let mut r = registry("choose_dim");
        let me = Uuid::from_u128(1);
        let origin = BlockPos::new(0, 64, 0);
        let end = Some("minecraft:the_end");
        let ow = Some("minecraft:overworld");
        let mut near = chamber(1, 1, 100);
        near.dimension = end.map(str::to_owned);
        let mut far = chamber(50, 1, 101);
        far.dimension = ow.map(str::to_owned);
        let legacy = chamber(80, 1, 102);
        r.upsert(near);
        r.upsert(far);
        r.upsert(legacy);
        // the nearest is in the End; the bot is in the overworld
        assert_eq!(r.choose(me, None, origin, ow).unwrap().trapdoor.x, 50);
        assert_eq!(
            r.choose_to_pull(me, Some("x"), origin, end)
                .unwrap()
                .trapdoor
                .x,
            1
        );
        // a chamber with no dimension is in the overworld; a bot that
        // doesn't know its dimension asks for any
        assert_eq!(r.count_in(me, ow), 2);
        assert_eq!(r.count_in(me, end), 1);
        assert_eq!(r.count_in(me, None), 3);
        let nether = Some("minecraft:the_nether");
        assert_eq!(r.count_in(me, nether), 0);
        assert!(
            r.forget(me, None, origin, nether).is_none(),
            "an old chamber is not in the nether"
        );
        assert_eq!(r.forget(me, None, origin, ow).unwrap().trapdoor.x, 50);
        assert_eq!(r.forget(me, None, origin, ow).unwrap().trapdoor.x, 80);
        assert!(r.forget(me, None, origin, ow).is_none());
        assert!(r.owns_any(me));
    }

    #[test]
    fn a_label_goes_to_the_newest_chamber_in_the_bots_dimension() {
        let mut r = registry("label_dim");
        let me = Uuid::from_u128(1);
        let mut end = chamber(9, 1, 101);
        end.dimension = Some("minecraft:the_end".into());
        r.upsert(chamber(0, 1, 100));
        r.upsert(end);
        // the End one is newer, but the bot is in the overworld
        let ow = Some("minecraft:overworld");
        assert_eq!(r.set_label(me, "home", ow), Ok(()));
        assert_eq!(r.chambers[0].label.as_deref(), Some("home"));
        assert_eq!(r.chambers[1].label, None);
        let nether = Some("minecraft:the_nether");
        assert_eq!(
            r.set_label(me, "x", nether),
            Err(LabelError::NoChamber),
            "the old one is in the overworld"
        );
        let mut r = registry("label_dim2");
        let mut end = chamber(9, 1, 101);
        end.dimension = Some("minecraft:the_end".into());
        r.upsert(end);
        assert_eq!(r.set_label(me, "x", ow), Err(LabelError::NoChamber));
    }

    #[test]
    fn labels_follow_the_api_rule() {
        let mut r = registry("label_rule");
        let me = Uuid::from_u128(1);
        assert_eq!(r.set_label(me, "base", None), Err(LabelError::NoChamber));
        r.upsert(chamber(0, 1, 100));
        for bad in [
            "",
            "a b",
            "x".repeat(33).as_str(),
            "caf\u{e9}",
            "a/b",
            "a?b",
        ] {
            assert_eq!(
                r.set_label(me, bad, None),
                Err(LabelError::Invalid),
                "{bad:?}"
            );
        }
        assert_eq!(r.chambers[0].label, None);
        assert_eq!(r.set_label(me, "Base_2-b", None), Ok(()));
        assert_eq!(r.chambers[0].label.as_deref(), Some("Base_2-b"));
    }

    #[test]
    fn choose_by_label_else_nearest() {
        let mut r = registry("choose");
        let me = Uuid::from_u128(1);
        r.upsert(chamber(1, 2, 101)); // someone else's, nearest
        r.upsert(chamber(20, 1, 102));
        r.upsert(chamber(40, 1, 103));
        r.set_label(me, "far", None).unwrap();
        let origin = BlockPos::new(0, 64, 0);
        assert_eq!(r.choose(me, None, origin, None).unwrap().trapdoor.x, 20);
        assert_eq!(
            r.choose(me, Some("FAR"), origin, None).unwrap().trapdoor.x,
            40
        );
        assert!(r.choose(me, Some("nope"), origin, None).is_none());
        assert!(r.choose(Uuid::from_u128(9), None, origin, None).is_none());
    }

    #[test]
    fn broken_trapdoor_removed_unloaded_kept() {
        let mut r = registry("trapdoor");
        r.upsert(chamber(0, 1, 100));
        r.upsert(chamber(5, 1, 101));
        let removed = r.sweep_ow(0, |p| if p.x == 0 { Some(false) } else { None }, |_| true);
        assert_eq!(removed.len(), 1);
        assert_eq!(r.chambers.len(), 1);
        assert!(r.remove_trapdoor(BlockPos::new(5, 65, 0), None).is_some());
    }

    #[test]
    fn only_chambers_in_the_bots_dimension_are_swept() {
        let mut r = registry("dimension");
        let mut nether = chamber(0, 1, 100);
        nether.dimension = Some("minecraft:the_nether".into());
        r.upsert(nether);
        r.upsert(chamber(5, 1, 101)); // an old one: the overworld
        let broken = |_| Some(false);
        // in the end, the same coordinates mean nothing
        let end = ("minecraft:the_end", None);
        assert!(r.sweep(0, end, broken, |_| true).is_empty());
        let gone = r.sweep(0, (DEFAULT_DIMENSION, None), broken, |_| true);
        assert_eq!(gone.len(), 1);
        assert_eq!(gone[0].trapdoor.x, 5);
        let gone = r.sweep(0, ("minecraft:the_nether", None), broken, |_| true);
        assert_eq!(gone.len(), 1);
        assert!(r.chambers.is_empty());
    }

    /// The running job's chamber is its pull's to report: the sweep leaves
    /// that trapdoor alone, and still takes the owner's other chambers.
    #[test]
    fn the_running_jobs_trapdoor_is_not_swept() {
        let mut r = registry("running");
        r.upsert(chamber(0, 1, 100));
        r.upsert(chamber(5, 1, 101));
        r.pearl_removed(Uuid::from_u128(100), 10, |_| true);
        r.pearl_removed(Uuid::from_u128(101), 10, |_| true);
        let later = 10 + REMOVAL_CONFIRM_TICKS;
        let running = Some(BlockPos::new(0, 65, 0));
        let ok = |_| Some(true);
        let gone = r.sweep(later, (DEFAULT_DIMENSION, running), ok, |_| true);
        assert_eq!(gone.len(), 1);
        assert_eq!(gone[0].trapdoor.x, 5, "the same owner's other chamber");
        assert_eq!(r.chambers.len(), 1);
        assert_eq!(r.chambers[0].removed_at, Some(10), "still to be decided");
        // not even a broken trapdoor there, while the job runs
        let broken = |_| Some(false);
        assert!(
            r.sweep(later, (DEFAULT_DIMENSION, running), broken, |_| true)
                .is_empty()
        );
        // the job is over: the next sweep decides
        let gone = r.sweep(later, (DEFAULT_DIMENSION, None), ok, |_| true);
        assert_eq!(gone.len(), 1);
    }

    /// A used label goes back to the next pearl in the same chamber of the
    /// same world only.
    #[test]
    fn used_labels_keep_to_their_dimension() {
        let mut r = registry("used_dim");
        let me = Uuid::from_u128(1);
        let nether = "minecraft:the_nether";
        let in_nether = |pearl| {
            let mut c = chamber(0, 1, pearl);
            c.dimension = Some(nether.into());
            c
        };
        r.upsert(in_nether(100));
        assert_eq!(r.set_label(me, "hub", Some(nether)), Ok(()));
        assert!(r.used(BlockPos::new(0, 65, 0), Some(nether)).is_some());
        // the same coordinates in the overworld: another chamber, no label
        r.upsert(chamber(0, 1, 200));
        assert_eq!(r.chambers[0].label, None);
        r.upsert(in_nether(101));
        assert_eq!(r.chambers[1].label.as_deref(), Some("hub"));
    }

    #[test]
    fn the_same_coordinates_in_another_dimension_are_another_chamber() {
        let mut r = registry("two_worlds");
        let in_dim = |owner, pearl, dim: &str| {
            let mut c = chamber(0, owner, pearl);
            c.dimension = Some(dim.into());
            c
        };
        let (ow, nether) = (DEFAULT_DIMENSION, "minecraft:the_nether");
        assert!(r.upsert(in_dim(1, 100, ow)));
        // not over the overworld one
        assert!(r.upsert(in_dim(2, 200, nether)));
        assert_eq!(r.chambers.len(), 2);
        let td = BlockPos::new(0, 65, 0);
        // a pull in the nether uses up the nether one only
        let used = r.used(td, Some(nether)).unwrap();
        assert_eq!(used.owner, Uuid::from_u128(2));
        assert!(r.upsert(in_dim(2, 201, nether)));
        let gone = r.remove_trapdoor(td, Some(nether)).unwrap();
        assert_eq!(gone.owner, Uuid::from_u128(2));
        assert!(r.remove_trapdoor(td, Some(nether)).is_none());
        assert_eq!(r.chambers[0].owner, Uuid::from_u128(1));
        // an imported chamber elsewhere doesn't take this world's pearl
        let mut imported = in_dim(3, 0, nether);
        imported.pearl_uuid = Uuid::nil();
        r.chambers.push(imported);
        let end = Some("minecraft:the_end");
        assert_eq!(r.adopt(td, end, Uuid::from_u128(9), td), None);
        let found = r.adopt(td, Some(nether), Uuid::from_u128(9), td);
        assert_eq!(found, Some(Uuid::from_u128(3)));
        // an old chamber with no dimension is in the overworld only
        let mut r = registry("two_worlds_old");
        r.upsert(chamber(0, 1, 100));
        assert!(r.remove_trapdoor(td, Some(nether)).is_none());
        assert!(!r.chambers[0].in_dimension(Some(nether)));
        assert!(r.chambers[0].in_dimension(None), "any, when not known");
        assert!(r.remove_trapdoor(td, Some(ow)).is_some());
    }

    #[test]
    fn owner_names_are_remembered_and_saved() {
        let mut r = registry("owner_names");
        r.upsert(chamber(1, 7, 1));
        r.upsert(chamber(2, 8, 2));
        r.save_if_dirty().unwrap();
        r.set_owner_name(Uuid::from_u128(7), "8th");
        assert_eq!(r.chambers[0].owner_name.as_deref(), Some("8th"));
        assert_eq!(r.chambers[1].owner_name, None);
        assert!(r.dirty);
        r.save_if_dirty().unwrap();
        r.set_owner_name(Uuid::from_u128(7), "8th");
        assert!(!r.dirty, "the same name is no change");
        // the same pearl seen again with a name: remembered
        let mut c = chamber(2, 8, 2);
        c.owner_name = Some("nine".into());
        assert!(!r.upsert(c));
        assert!(r.dirty);
        let loaded = Registry::load(r.path.clone()).unwrap();
        assert_eq!(loaded.chambers[0].owner_name.as_deref(), Some("8th"));
    }

    #[test]
    fn old_files_load_and_get_a_dimension() {
        let mut r = registry("old_file");
        let old = r#"[{"pos":[0,64,0],"trapdoor":[0,65,0],"owner":"00000000-0000-0000-0000-000000000001",
            "pearl_uuid":"00000000-0000-0000-0000-000000000064","label":null,"seen_at":0}]"#;
        fs::write(&r.path, old).unwrap();
        r = Registry::load(r.path.clone()).unwrap();
        assert_eq!(r.chambers[0].dimension, None);
        let bytes = serde_json::to_string(&r.chambers).unwrap();
        assert!(!bytes.contains("dimension"), "none isn't written");
        assert_eq!(r.chambers[0].owner_name, None);
        assert!(!bytes.contains("owner_name"), "none isn't written");
        // seen again from the overworld: stamped
        let mut c = chamber(0, 1, 100);
        c.dimension = Some(DEFAULT_DIMENSION.into());
        assert!(!r.upsert(c));
        assert!(r.dirty);
        assert_eq!(r.chambers[0].dimension.as_deref(), Some(DEFAULT_DIMENSION));
    }

    #[test]
    fn missing_pearl_alone_keeps_the_chamber() {
        // a pull that found no pearl changes nothing here
        let mut r = registry("missing");
        r.upsert(chamber(0, 1, 100));
        assert!(r.sweep_ow(1000, |_| Some(true), |_| true).is_empty());
        assert_eq!(r.chambers.len(), 1);
    }

    #[test]
    fn pearl_removal_near_with_owner_online_drops_the_chamber() {
        let mut r = registry("removal");
        r.upsert(chamber(0, 1, 100)); // removed near us, owner stays
        r.upsert(chamber(5, 2, 101)); // removed near us, owner logged out
        r.upsert(chamber(9, 3, 102)); // removed while we were far away
        r.pearl_removed(Uuid::from_u128(100), 10, |_| true);
        r.pearl_removed(Uuid::from_u128(101), 10, |_| true);
        r.pearl_removed(Uuid::from_u128(102), 10, |_| false);
        let online = |u: Uuid| u != Uuid::from_u128(2);
        let ok = |_| Some(true);
        assert!(
            r.sweep_ow(10 + REMOVAL_CONFIRM_TICKS - 1, ok, online)
                .is_empty()
        );
        let removed = r.sweep_ow(10 + REMOVAL_CONFIRM_TICKS, ok, online);
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].owner, Uuid::from_u128(1));
        // the logout removal is forgotten, not acted on later
        assert_eq!(r.chambers.len(), 2);
        assert!(r.chambers.iter().all(|c| c.removed_at.is_none()));
        assert!(r.sweep_ow(1000, ok, |_| true).is_empty());
    }

    #[test]
    fn a_dropped_chamber_comes_back_with_its_pearl() {
        let mut r = registry("back");
        r.upsert(chamber(0, 1, 100));
        r.upsert(chamber(5, 2, 101));
        assert_eq!(r.set_label(Uuid::from_u128(1), "base", None), Ok(()));
        // both pearls go while the tab list still shows the owners (a late
        // logout looks like this)
        r.pearl_removed(Uuid::from_u128(100), 10, |_| true);
        r.pearl_removed(Uuid::from_u128(101), 10, |_| true);
        let ok = |_| Some(true);
        assert_eq!(
            r.sweep_ow(10 + REMOVAL_CONFIRM_TICKS, ok, |_| true).len(),
            2
        );
        assert!(r.chambers.is_empty());
        assert!(r.pearl_back(Uuid::from_u128(999)).is_none(), "never known");
        // owner 1 logs back in: the pearl shows up again, with its label
        let back = r.pearl_back(Uuid::from_u128(100)).cloned().unwrap();
        assert_eq!(
            (back.owner, back.label.as_deref()),
            (Uuid::from_u128(1), Some("base"))
        );
        assert_eq!(back.removed_at, None);
        assert!(r.used_labels.is_empty());
        assert!(r.pearl_back(Uuid::from_u128(100)).is_none(), "once");
        // someone else's pearl took chamber 5 meanwhile: 101 isn't restored
        r.upsert(chamber(5, 3, 300));
        assert!(r.pearl_back(Uuid::from_u128(101)).is_none());
        assert_eq!(r.chambers.len(), 2);
        // a broken trapdoor's chamber is not kept for later
        r.sweep_ow(1000, |p| Some(p.x != 0), |_| true);
        assert!(r.gone.is_empty());
        // a pull that was really a late logout: the pearl comes back too
        assert!(r.used(BlockPos::new(5, 65, 0), None).is_some());
        assert_eq!(
            r.pearl_back(Uuid::from_u128(300)).map(|c| c.owner),
            Some(Uuid::from_u128(3))
        );
    }

    #[test]
    fn a_used_pearls_label_goes_to_the_next_pearl_in_that_chamber() {
        let mut r = registry("used_label");
        r.upsert(chamber(1, 1, 10));
        r.upsert(chamber(2, 1, 20));
        assert_eq!(r.set_label(Uuid::from_u128(1), "stash", None), Ok(()));
        // pulled: removed while the owner stays online
        r.pearl_removed(Uuid::from_u128(20), 100, |_| true);
        let gone = r.sweep_ow(100 + REMOVAL_CONFIRM_TICKS, |_| Some(true), |_| true);
        assert_eq!(gone.len(), 1);
        // someone else's pearl there doesn't get it; the owner's next one does
        r.upsert(chamber(2, 2, 30));
        assert_eq!(r.chambers.last().unwrap().label, None);
        r.remove_trapdoor(BlockPos::new(2, 65, 0), None);
        r.upsert(chamber(2, 1, 40));
        assert_eq!(r.chambers.last().unwrap().label.as_deref(), Some("stash"));
        // used once
        assert!(r.used_labels.is_empty());
        // a pull ends the same way
        r.used(BlockPos::new(2, 65, 0), None);
        r.upsert(chamber(2, 1, 50));
        assert_eq!(r.chambers.last().unwrap().label.as_deref(), Some("stash"));
    }

    #[test]
    fn a_broken_chamber_forgets_its_label() {
        let mut r = registry("broken_label");
        r.upsert(chamber(1, 1, 10));
        assert_eq!(r.set_label(Uuid::from_u128(1), "base", None), Ok(()));
        r.sweep_ow(1, |_| Some(false), |_| true);
        r.upsert(chamber(1, 1, 11));
        assert_eq!(r.chambers[0].label, None);
    }

    #[test]
    fn forget_only_drops_your_own() {
        let mut r = registry("forget");
        let (me, other) = (Uuid::from_u128(1), Uuid::from_u128(2));
        r.upsert(chamber(0, 2, 100));
        r.upsert(chamber(5, 1, 101));
        r.upsert(chamber(9, 1, 102));
        r.set_label(me, "far", None).unwrap();
        let origin = BlockPos::new(0, 64, 0);
        assert!(r.forget(Uuid::from_u128(3), None, origin, None).is_none());
        assert!(r.forget(other, Some("far"), origin, None).is_none());
        assert_eq!(
            r.forget(me, Some("far"), origin, None).unwrap().trapdoor.x,
            9
        );
        assert_eq!(r.forget(me, None, origin, None).unwrap().trapdoor.x, 5);
        assert!(r.forget(me, None, origin, None).is_none());
        assert_eq!(r.chambers.len(), 1);
        assert_eq!(r.chambers[0].owner, other);
    }

    #[test]
    fn forget_ignores_another_owners_chamber_at_the_same_trapdoor() {
        let mut r = registry("forget_dup");
        let (me, other) = (Uuid::from_u128(1), Uuid::from_u128(2));
        r.chambers.push(chamber(0, 2, 100));
        r.chambers.push(chamber(0, 1, 101));
        let origin = BlockPos::new(0, 64, 0);
        let gone = r.forget(me, None, origin, None).unwrap();
        assert_eq!((gone.owner, gone.pearl_uuid), (me, Uuid::from_u128(101)));
        assert_eq!(r.chambers.len(), 1);
        assert_eq!(r.chambers[0].owner, other);
    }

    #[test]
    fn imported_chamber_adopts_its_pearl_once() {
        let mut r = Registry::default();
        let td = BlockPos::new(0, 65, 0);
        r.chambers.push(Chamber {
            pos: td,
            trapdoor: td,
            owner: Uuid::from_u128(1),
            pearl_uuid: Uuid::nil(),
            label: Some("base".into()),
            owner_name: None,
            seen_at: 0,
            dimension: None,
            removed_at: None,
        });
        assert_eq!(
            r.adopt(BlockPos::new(9, 9, 9), None, Uuid::from_u128(100), td),
            None
        );
        let pos = BlockPos::new(0, 64, 0);
        assert_eq!(
            r.adopt(td, None, Uuid::from_u128(100), pos),
            Some(Uuid::from_u128(1))
        );
        assert_eq!(r.chambers[0].pearl_uuid, Uuid::from_u128(100));
        assert_eq!(r.chambers[0].pos, pos);
        assert!(r.dirty);
        // adopted: a second unknown pearl there is not taken
        assert_eq!(r.adopt(td, None, Uuid::from_u128(101), pos), None);
        assert_eq!(r.chambers[0].label.as_deref(), Some("base"));
    }

    #[test]
    fn a_dimension_has_a_short_tag() {
        let mut c = Chamber {
            pos: BlockPos::new(0, 0, 0),
            trapdoor: BlockPos::new(0, 1, 0),
            owner: Uuid::from_u128(1),
            pearl_uuid: Uuid::from_u128(2),
            label: None,
            owner_name: None,
            seen_at: 0,
            dimension: None,
            removed_at: None,
        };
        assert_eq!(c.dimension_tag(), "overworld");
        for (dim, tag) in [
            ("minecraft:the_nether", "nether"),
            ("minecraft:the_end", "end"),
            ("minecraft:overworld", "overworld"),
            ("mod:deep_dark", "deep_dark"),
        ] {
            c.dimension = Some(dim.to_owned());
            assert_eq!(c.dimension_tag(), tag);
        }
    }

    #[test]
    fn reset_backs_up_privately_without_overwriting() {
        let mut r = registry("reset_backup");
        let dir = r.path.parent().unwrap().to_path_buf();
        assert_eq!(r.reset(100).unwrap(), None);
        r.upsert(chamber(1, 1, 10));
        let b1 = r.reset(100).unwrap().unwrap();
        assert!(b1.exists());
        assert!(r.chambers.is_empty());
        assert!(r.dirty);
        assert!(!b1.with_file_name(format!("{}.tmp", b1.file_name().unwrap().to_string_lossy())).exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&b1).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        r.upsert(chamber(2, 1, 11));
        let b2 = r.reset(100).unwrap().unwrap();
        assert_ne!(b1, b2);
        assert!(b1.exists() && b2.exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn upsert_keeps_explicit_label_and_ignores_nil_pearl_collision() {
        let mut r = registry("upsert_label_nil");
        let mut imported = chamber(0, 1, 0);
        imported.pearl_uuid = Uuid::nil();
        r.upsert(imported);
        let mut other = chamber(5, 2, 0);
        other.pearl_uuid = Uuid::nil();
        r.upsert(other);
        assert_eq!(r.chambers.len(), 2, "nil UUID must not collide");

        let mut moved = chamber(5, 2, 200);
        moved.label = Some("stash".into());
        r.upsert(moved);
        let mut dest = chamber(10, 2, 300);
        dest.label = None;
        r.upsert(dest);
        let mut moving_in = chamber(10, 2, 200);
        moving_in.label = None;
        r.upsert(moving_in);
        let c = r
            .chambers
            .iter()
            .find(|c| c.pearl_uuid == Uuid::from_u128(200))
            .unwrap();
        assert_eq!(c.label.as_deref(), Some("stash"));
    }

    #[test]
    fn choose_handles_extreme_coords_and_prefers_live_chambers() {
        let mut r = registry("extreme_dist");
        let me = Uuid::from_u128(1);
        let mut far = chamber(i32::MAX, 1, 10);
        far.trapdoor = BlockPos::new(i32::MAX, 65, i32::MAX);
        let mut near = chamber(0, 1, 11);
        near.trapdoor = BlockPos::new(10, 65, 0);
        r.upsert(far);
        r.upsert(near);
        let from = BlockPos::new(i32::MIN, 65, i32::MIN);
        assert_eq!(
            r.choose(me, None, from, None).unwrap().pearl_uuid,
            Uuid::from_u128(11)
        );
        r.pearl_removed(Uuid::from_u128(11), 1, |_| true);
        assert_eq!(
            r.choose(me, None, BlockPos::new(0, 65, 0), None)
                .unwrap()
                .pearl_uuid,
            Uuid::from_u128(10)
        );
    }

    #[test]
    fn used_labels_and_gone_evict_past_cap() {
        let mut r = registry("caps");
        for i in 0..(USED_LABELS_CAP + 5) as i32 {
            let mut c = chamber(i, 1, i as u128 + 1);
            c.label = Some(format!("l{i}"));
            r.upsert(c);
            r.used(BlockPos::new(i, 65, 0), None);
        }
        assert_eq!(r.used_labels.len(), USED_LABELS_CAP);
        assert_eq!(r.gone.len(), GONE_CAP.min(USED_LABELS_CAP + 5));
    }
}
