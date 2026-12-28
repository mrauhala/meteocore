//! A byte bound on the snapshots and manifests Icechunk caches (#1615).
//!
//! Icechunk keeps each decoded, as one buffer, in caches that count nodes and
//! chunk references. Every one it reads passes [`super::MeteredStorage`]
//! first, which knows the most it decodes to: here those are added up, and
//! past the limit the ones read longest ago are removed from Icechunk's
//! caches. A removed object still in use, or still being read, lives until
//! its readers are done and is read again when next needed.
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, OnceLock, Weak},
};

use icechunk::{
    asset_manager::AssetManager,
    format::{ManifestId, SnapshotId, MANIFESTS_FILE_PATH, SNAPSHOTS_FILE_PATH},
};

/// What each object is charged beside its decoded bytes: its cache entry and
/// the nodes a snapshot keeps parsed.
const OVERHEAD: u64 = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Object {
    Snapshot(SnapshotId),
    Manifest(ManifestId),
}

impl Object {
    /// The cached object `path` holds; `None` for anything else.
    fn at(path: &str) -> Option<Self> {
        let (folder, id) = path.split_once('/')?;
        match folder {
            SNAPSHOTS_FILE_PATH => id.try_into().ok().map(Self::Snapshot),
            MANIFESTS_FILE_PATH => id.try_into().ok().map(Self::Manifest),
            _ => None,
        }
    }
}

pub(crate) struct Held {
    limit: std::sync::atomic::AtomicU64,
    /// Oldest first. An object Icechunk evicted by itself still counts, so
    /// this never says less than it holds.
    read: Mutex<VecDeque<(Object, u64)>>,
    /// Weak: the asset manager owns the storage that owns this.
    assets: OnceLock<Weak<AssetManager>>,
}

impl Held {
    pub(super) fn new(limit: u64) -> Self {
        Self {
            limit: limit.into(),
            read: Default::default(),
            assets: OnceLock::new(),
        }
    }

    pub(super) fn bound(&self, assets: &Arc<AssetManager>) {
        let _ = self.assets.set(Arc::downgrade(assets));
    }

    /// Icechunk is about to have `path`, which decodes to at most `decoded`
    /// bytes: make room for it.
    pub(super) fn admit(&self, path: &str, decoded: u64) {
        let Some(object) = Object::at(path) else {
            return;
        };
        let removed = self.make_room(object, decoded);
        let Some(assets) = self.assets.get().and_then(Weak::upgrade) else {
            return;
        };
        for object in removed {
            match object {
                Object::Snapshot(id) => assets.remove_cached_snapshot(&id),
                Object::Manifest(id) => assets.remove_cached_manifest(&id),
            }
        }
    }

    /// Count `object` as read last, and take out the oldest others until all
    /// fit the limit.
    fn make_room(&self, object: Object, decoded: u64) -> Vec<Object> {
        let limit = self.limit.load(std::sync::atomic::Ordering::Relaxed);
        let mut read = self.read.lock().unwrap_or_else(|e| e.into_inner());
        read.retain(|(other, _)| *other != object);
        read.push_back((object, decoded.saturating_add(OVERHEAD)));
        let mut total = read
            .iter()
            .fold(0u64, |total, (_, bytes)| total.saturating_add(*bytes));
        let mut removed = Vec::new();
        while total > limit && read.len() > 1 {
            if let Some((object, bytes)) = read.pop_front() {
                total = total.saturating_sub(bytes);
                removed.push(object);
            }
        }
        removed
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.read.lock().unwrap().len()
    }

    #[cfg(test)]
    pub(crate) fn set_limit(&self, bytes: u64) {
        self.limit
            .store(bytes, std::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_oldest_objects_leave_until_the_rest_fits() {
        let held = Held::new(100 + 3 * OVERHEAD);
        let ids: Vec<Object> = (0..4u8)
            .map(|n| Object::Manifest(ManifestId::new([n; 12])))
            .collect();
        assert!(held.make_room(ids[0].clone(), 30).is_empty());
        assert!(held.make_room(ids[1].clone(), 30).is_empty());
        // Read again: counted once, and now the newest.
        assert!(held.make_room(ids[0].clone(), 30).is_empty());
        assert!(held.make_room(ids[2].clone(), 40).is_empty());
        assert_eq!(held.make_room(ids[3].clone(), 20), [ids[1].clone()]);
        // One larger than the limit stays alone, and never adds up past it.
        assert_eq!(held.make_room(ids[1].clone(), u64::MAX).len(), 3);
        assert_eq!(held.len(), 1);
    }

    #[test]
    fn only_snapshots_and_manifests_are_counted() {
        let id = ManifestId::new([7; 12]).to_string();
        assert!(matches!(
            Object::at(&format!("manifests/{id}")),
            Some(Object::Manifest(_))
        ));
        assert!(matches!(
            Object::at(&format!("snapshots/{id}")),
            Some(Object::Snapshot(_))
        ));
        for path in [
            format!("transactions/{id}"),
            format!("chunks/{id}"),
            "repo".into(),
            "manifests/none".into(),
        ] {
            assert!(Object::at(&path).is_none(), "{path}");
        }
    }
}
