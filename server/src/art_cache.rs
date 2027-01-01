use std::{
    cell::{Cell, RefCell},
    cmp::Reverse,
    collections::{HashMap, HashSet},
    fs,
    io::{self, BufWriter, Cursor, Read, Write},
    path::{Path, PathBuf},
    time::SystemTime,
};

use image::{ImageReader, Limits, codecs::jpeg::JpegEncoder, imageops::FilterType};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use uuid::Uuid;

pub const MAX_BYTES: u64 = 2_000_000_000;
const MAX_IMAGE_BYTES: u64 = 2 * 1024 * 1024;
pub const IMPORT_BATCH_SIZE: usize = 16;
const DISK_RESERVE: u64 = 512 * 1024 * 1024;

#[cfg(unix)]
fn available_bytes(root: &Path) -> io::Result<u64> {
    let fs = rustix::fs::statvfs(root)?;
    Ok(fs.f_bavail.saturating_mul(fs.f_frsize))
}

#[cfg(not(unix))]
fn available_bytes(_: &Path) -> io::Result<u64> {
    Err(io::ErrorKind::Unsupported.into())
}

fn check_space(available: u64, pending: u64) -> io::Result<()> {
    if available < DISK_RESERVE.saturating_add(pending) {
        return Err(io::ErrorKind::StorageFull.into());
    }
    Ok(())
}

// Publish the last complete listing atomically with the covers. Older indexes
// and archives without a listing use the original array format.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Index<C, M> {
    Library { covers: C, confirmed: M },
    Covers(C),
}

// None means present; Some records first confirmed absence even if no JPEG fit.
type Confirmed = HashMap<String, Option<u64>>;

#[derive(Clone, Serialize, Deserialize)]
struct Cover {
    album: String,
    revision: String,
    id: String,
    // Only in-flight downloads need to observe foreground selections.
    #[serde(skip)]
    selection: u64,
    // An explicit pin also supersedes playback still queued behind a different album.
    #[serde(skip)]
    pinned_through: u64,
    played: u64,
    // Older entries have only `played`. New paused or manually saved art can have no play.
    #[serde(default)]
    added: u64,
    #[serde(default)]
    member: bool,
    #[serde(default)]
    removed: Option<u64>,
    #[serde(default)]
    bulk: bool,
    size: u64,
    digest: String,
    // A bad read invalidates this JPEG, not the album's retention history.
    #[serde(skip)]
    invalid: Cell<bool>,
}

impl Cover {
    fn path(&self, root: &Path) -> PathBuf {
        root.join(format!("{}.jpg", self.id))
    }

    fn present(&self, root: &Path) -> bool {
        !self.invalid.get()
            && self.id.len() == 32
            && self.id.bytes().all(|byte| byte.is_ascii_hexdigit())
            && (1..=MAX_IMAGE_BYTES).contains(&self.size)
            && fs::symlink_metadata(self.path(root))
                .is_ok_and(|file| file.is_file() && file.len() == self.size)
    }

    fn age_start(&self) -> u64 {
        self.played.max(self.removed.unwrap_or(self.added))
    }

    fn expired(&self, now: u64, days: u32) -> bool {
        !self.member && now.saturating_sub(self.age_start()) >= u64::from(days) * 86_400
    }

    fn priority(&self) -> (bool, Reverse<u64>, Reverse<u64>) {
        (
            self.bulk,
            Reverse(self.played.max(self.added)),
            Reverse(self.selection),
        )
    }
}

/// Prepare one image at a time on a blocking worker, outside the archive lock.
pub struct LibraryCover {
    cover: Cover,
    jpeg: Vec<u8>,
}

impl LibraryCover {
    pub fn prepare(album: &str, revision: &str, bytes: &[u8]) -> io::Result<Self> {
        let jpeg = encode_cover(bytes, 800)?;
        let cover = Cover {
            album: album.to_owned(),
            revision: revision.to_owned(),
            id: Uuid::new_v4().simple().to_string(),
            selection: 0,
            pinned_through: 0,
            played: 0,
            added: 0,
            member: false,
            removed: None,
            bulk: false,
            size: jpeg.len() as u64,
            digest: format!("{:x}", Sha256::digest(&jpeg)),
            invalid: Cell::new(false),
        };
        Ok(Self { cover, jpeg })
    }
}

#[derive(Default)]
pub struct ImportResult {
    pub imported: usize,
    pub skipped: usize,
}

/// Synchronous store for one connection. Call from a blocking worker, not the async executor.
pub struct ArtCache {
    root: PathBuf,
    days: u32,
    limit: u64,
    free_space: fn(&Path) -> io::Result<u64>,
    covers: Vec<Cover>,
    confirmed: Confirmed,
    albums: HashMap<String, usize>,
    bytes: u64,
    version: u64,
    manifest: RefCell<Option<(SystemTime, Vec<String>)>>,
}

impl ArtCache {
    pub fn open(root: PathBuf, now: u64, days: u32) -> io::Result<Self> {
        let mut directory = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            directory.mode(0o700);
        }
        directory.recursive(true).create(&root)?;
        let index = root.join("index.json");
        let (mut covers, confirmed) = match fs::read(&index) {
            Ok(bytes) => match serde_json::from_slice::<Index<Vec<Cover>, Confirmed>>(&bytes) {
                Ok(Index::Library { covers, confirmed }) => (covers, confirmed),
                Ok(Index::Covers(covers)) => (covers, Confirmed::new()),
                Err(_) => Default::default(),
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => Default::default(),
            Err(error) => return Err(error),
        };
        covers.sort_by_key(Cover::priority);
        let count = covers.len();
        let mut albums = HashSet::new();
        let mut files = HashSet::new();
        covers.retain(|cover| {
            cover.present(&root)
                && albums.insert(cover.album.clone())
                && files.insert(cover.path(&root))
        });
        // A crash can leave either a staged file or a JPEG not yet referenced by the index.
        for entry in fs::read_dir(&root)? {
            let path = entry?.path();
            if (path.extension().is_some_and(|ext| ext == "jpg") && !files.contains(&path))
                || path
                    .file_name()
                    .is_some_and(|name| name.as_encoded_bytes().starts_with(b".tmp"))
            {
                let _ = fs::remove_file(path);
            }
        }
        if covers.len() != count {
            save_index(&root, &covers, &confirmed)?;
        }
        let mut cache = Self {
            root,
            days,
            limit: MAX_BYTES,
            free_space: available_bytes,
            covers: Vec::new(),
            confirmed,
            albums: HashMap::new(),
            bytes: 0,
            version: 0,
            manifest: RefCell::default(),
        };
        cache.install(covers);
        cache.prune(now, days, MAX_BYTES);
        Ok(cache)
    }

    pub fn stats(&self) -> (usize, u64) {
        (self.covers.len(), self.bytes)
    }

    pub fn clear(&mut self) -> io::Result<()> {
        save_index(&self.root, &[], &Confirmed::new())?;
        self.confirmed.clear();
        self.install(Vec::new());
        Ok(())
    }

    fn album(&self, album: &str) -> Option<&Cover> {
        self.albums.get(album).map(|&index| &self.covers[index])
    }

    pub fn has_revision(&self, album: &str, revision: &str) -> bool {
        self.album(album)
            .is_some_and(|cover| cover.revision == revision && cover.present(&self.root))
    }

    pub fn age_start(&self, album: &str) -> Option<u64> {
        self.album(album)
            .map(Cover::age_start)
            .or_else(|| self.confirmed.get(album).copied().flatten())
    }

    pub fn member(&self, album: &str) -> bool {
        self.album(album).map_or_else(
            || self.confirmed.get(album) == Some(&None),
            |cover| cover.member,
        )
    }

    /// `since` is the foreground version before the page request. The caller checks
    /// generation and cancellation under the archive lock before submitting each batch.
    pub fn import_batch(
        &mut self,
        mut batch: Vec<LibraryCover>,
        since: u64,
        now: u64,
    ) -> io::Result<ImportResult> {
        if batch.len() > IMPORT_BATCH_SIZE {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut seen = HashSet::new();
        batch.retain_mut(|image| {
            let cover = &mut image.cover;
            if !seen.insert(cover.album.clone())
                || self.superseded(&cover.album, since)
                || self.has_revision(&cover.album, &cover.revision)
            {
                return false;
            }
            // Preserve playback history even if capacity recovery drops a missing JPEG.
            cover.member = true;
            cover.bulk = true;
            cover.added = now;
            if let Some(old) = self.album(&cover.album) {
                cover.played = old.played;
                cover.added = old.added;
                cover.bulk = old.bulk;
                cover.selection = old.selection;
                cover.pinned_through = old.pinned_through;
            }
            true
        });
        self.reclaim_capacity(&batch)?;
        let mut result = ImportResult::default();
        let mut bytes = self.bytes;
        for image in &batch {
            bytes -= self.album(&image.cover.album).map_or(0, |old| old.size);
            bytes += image.cover.size;
            if bytes > self.limit {
                result.skipped = batch.len() - result.imported;
                break;
            }
            result.imported += 1;
        }
        batch.truncate(result.imported);
        if !batch.is_empty() {
            self.commit(batch, now)?;
        }
        Ok(result)
    }

    /// Call only after a complete listing. A missing album that was never a member
    /// keeps its original retention date, as does an already-confirmed removal.
    pub fn reconcile(&mut self, members: &HashSet<String>, now: u64) -> io::Result<()> {
        let mut confirmed: Confirmed = members.iter().map(|album| (album.clone(), None)).collect();
        for (album, removed) in &self.confirmed {
            if !members.contains(album) {
                let removed = removed.unwrap_or(now);
                if now.saturating_sub(removed) < u64::from(self.days) * 86_400 {
                    confirmed.insert(album.clone(), Some(removed));
                }
            }
        }
        let mut next = self.covers.clone();
        let mut changed = confirmed != self.confirmed;
        for cover in &mut next {
            let member = members.contains(&cover.album);
            if member != cover.member {
                cover.member = member;
                cover.removed = (!member).then_some(now);
                changed = true;
            }
        }
        next.retain(|cover| !cover.expired(now, self.days));
        if changed || next.len() != self.covers.len() {
            // A full archive can still learn about albums without admitting JPEGs.
            // Reserve space for that growth, but allow a smaller index to reclaim space.
            let previous = match fs::metadata(self.root.join("index.json")) {
                Ok(file) => file.len(),
                Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
                Err(error) => return Err(error),
            };
            write_index(&self.root, &next, &confirmed, |staged| {
                if staged.metadata()?.len() > previous {
                    check_space((self.free_space)(&self.root)?, 0)?;
                }
                Ok(())
            })?;
            self.confirmed = confirmed;
            self.install(next);
        }
        Ok(())
    }

    pub fn store_collected(
        &mut self,
        mut image: LibraryCover,
        played: u64,
        paused_since: Option<u64>,
    ) -> io::Result<()> {
        // After JPEG loss a paused retry may be the only record of a later save.
        image.cover.played = played;
        image.cover.added = paused_since.unwrap_or_default();
        let start = image.cover.age_start();
        self.store_foreground(image, start)
    }

    pub fn store_selected(&mut self, mut image: LibraryCover, selected: u64) -> io::Result<()> {
        image.cover.added = selected;
        self.store_foreground(image, selected)
    }

    fn store_foreground(&mut self, mut image: LibraryCover, now: u64) -> io::Result<()> {
        let cover = &mut image.cover;
        cover.selection = self.version + 1;
        if let Some(old) = self.album(&cover.album) {
            cover.member = old.member;
            cover.removed = old.removed;
            // A stale pause guard must not shorten a newer manual save's lifetime.
            cover.added = cover.added.max(old.added);
            cover.played = cover.played.max(old.played);
        } else if let Some(removed) = self.confirmed.get(&cover.album) {
            cover.member = removed.is_none();
            cover.removed = *removed;
        }
        self.reclaim_capacity(std::slice::from_ref(&image))?;
        self.commit(vec![image], now)?;
        self.version += 1;
        Ok(())
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn superseded(&self, album: &str, since: u64) -> bool {
        // Eviction is not a competing selection, nor is an import for another album.
        self.album(album)
            .is_some_and(|cover| cover.selection > since)
    }

    pub fn pinned_after(&self, album: &str, sequence: u64) -> bool {
        self.album(album)
            .is_some_and(|cover| sequence <= cover.pinned_through)
    }

    pub fn pin_cached(&mut self, album: &str, revision: &str, observations: u64) -> Option<String> {
        if !self.touch(album, revision, 0) {
            return None;
        }
        let cover = &mut self.covers[self.albums[album]];
        cover.pinned_through = observations;
        Some(cover.id.clone())
    }

    // Zero promotes an existing selection without manufacturing a playback event.
    pub fn touch(&mut self, album: &str, revision: &str, played: u64) -> bool {
        let Some(&index) = self.albums.get(album) else {
            return false;
        };
        let cover = &self.covers[index];
        if cover.revision != revision || self.read_cover(cover).is_none() {
            return false;
        }
        if cover.bulk || played > cover.played {
            let mut next = self.covers.clone();
            next[index].bulk = false;
            next[index].played = cover.played.max(played);
            self.retain(&mut next, played);
            if save_index(&self.root, &next, &self.confirmed).is_err() {
                return false;
            }
            self.install(next);
        }
        self.version += 1;
        self.covers[self.albums[album]].selection = self.version;
        true
    }

    fn commit(&mut self, pending: Vec<LibraryCover>, now: u64) -> io::Result<()> {
        // Replacements coexist with the old JPEGs until atomic publication.
        let staging_bytes = pending.iter().map(|image| image.cover.size).sum();
        check_space((self.free_space)(&self.root)?, staging_bytes)?;
        let mut next = self.covers.clone();
        let mut files = HashMap::with_capacity(pending.len());
        for LibraryCover { cover, jpeg } in pending {
            files.insert(cover.id.clone(), (cover.path(&self.root), jpeg));
            if let Some(&index) = self.albums.get(&cover.album) {
                next[index] = cover;
            } else {
                next.push(cover);
            }
        }
        self.retain(&mut next, now);
        // A foreground image can itself lose to newer selections at capacity. Never
        // publish an unreferenced JPEG or drop the previous revision in that case.
        if next
            .iter()
            .filter(|cover| files.contains_key(&cover.id))
            .count()
            != files.len()
        {
            return Err(io::ErrorKind::StorageFull.into());
        }
        // Keep the previous revisions usable until every image and the index are durable.
        let result = (|| {
            for (path, jpeg) in files.values() {
                let mut file = NamedTempFile::new_in(&self.root)?;
                file.write_all(jpeg)?;
                file.as_file().sync_all()?;
                file.persist(path)?;
            }
            write_index(&self.root, &next, &self.confirmed, |_| {
                check_space((self.free_space)(&self.root)?, 0)
            })
        })();
        if let Err(error) = result {
            for (path, _) in files.into_values() {
                let _ = fs::remove_file(path);
            }
            return Err(error);
        }
        self.install(next);
        Ok(())
    }

    fn install(&mut self, next: Vec<Cover>) {
        self.albums = next
            .iter()
            .enumerate()
            .map(|(index, cover)| (cover.album.clone(), index))
            .collect();
        for old in &self.covers {
            if self
                .albums
                .get(&old.album)
                .is_none_or(|&index| next[index].id != old.id)
            {
                let _ = fs::remove_file(old.path(&self.root));
            }
        }
        self.bytes = next.iter().map(|cover| cover.size).sum();
        self.covers = next;
        self.manifest.get_mut().take();
    }

    // A lost JPEG must not force a false full result or eviction of a usable one.
    // Check the directory only under capacity pressure, never per imported image.
    fn reclaim_capacity(&mut self, batch: &[LibraryCover]) -> io::Result<()> {
        let growth: u64 = batch
            .iter()
            .map(|image| {
                let old_size = self.album(&image.cover.album).map_or(0, |old| old.size);
                image.cover.size.saturating_sub(old_size)
            })
            .sum();
        if self.bytes + growth > self.limit {
            let mut next = self.covers.clone();
            next.retain(|cover| cover.present(&self.root));
            if next.len() != self.covers.len() {
                save_index(&self.root, &next, &self.confirmed)?;
                self.install(next);
            }
        }
        Ok(())
    }

    fn retain(&self, covers: &mut Vec<Cover>, now: u64) {
        covers.sort_by_key(Cover::priority);
        let mut bytes = 0;
        covers.retain(|cover| {
            if cover.expired(now, self.days) {
                return false;
            }
            bytes += cover.size;
            bytes <= self.limit
        });
    }

    pub fn prune(&mut self, now: u64, days: u32, limit: u64) {
        self.days = days;
        self.limit = limit.min(MAX_BYTES);
        if self.bytes > self.limit || self.covers.iter().any(|cover| cover.expired(now, days)) {
            let mut next = self.covers.clone();
            self.retain(&mut next, now);
            // Expired covers must become inaccessible even when the index cannot be written.
            let _ = save_index(&self.root, &next, &self.confirmed);
            self.install(next);
        }
    }

    pub fn ids(&self) -> Vec<String> {
        // Unlinks change the directory timestamp. A failed read also invalidates the
        // manifest (including on filesystems with coarse directory timestamps).
        let modified = fs::metadata(&self.root).and_then(|dir| dir.modified()).ok();
        if let Some((saved, ids)) = self.manifest.borrow().as_ref()
            && Some(*saved) == modified
        {
            return ids.clone();
        }
        let ids: Vec<_> = self
            .covers
            .iter()
            .filter(|cover| cover.present(&self.root))
            .map(|cover| cover.id.clone())
            .collect();
        *self.manifest.borrow_mut() = modified.map(|stamp| (stamp, ids.clone()));
        ids
    }

    pub fn thumbnail(&self, id: &str) -> Option<Vec<u8>> {
        encode_cover(&self.read(id)?, 160).ok()
    }

    pub fn read(&self, id: &str) -> Option<Vec<u8>> {
        self.read_cover(self.covers.iter().find(|cover| cover.id == id)?)
    }

    fn read_cover(&self, cover: &Cover) -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        if cover.present(&self.root)
            && fs::File::open(cover.path(&self.root))
                .and_then(|file| file.take(cover.size + 1).read_to_end(&mut bytes))
                .is_ok()
            && format!("{:x}", Sha256::digest(&bytes)) == cover.digest
        {
            return Some(bytes);
        }
        cover.invalid.set(true);
        self.manifest.borrow_mut().take();
        None
    }
}

// Unlike small preferences, a library index needs buffered serialization.
fn save_index(root: &Path, covers: &[Cover], confirmed: &Confirmed) -> io::Result<()> {
    write_index(root, covers, confirmed, |_| Ok(()))
}

fn write_index(
    root: &Path,
    covers: &[Cover],
    confirmed: &Confirmed,
    before_publish: impl FnOnce(&fs::File) -> io::Result<()>,
) -> io::Result<()> {
    let mut file = NamedTempFile::new_in(root)?;
    let mut writer = BufWriter::new(&mut file);
    let index = if confirmed.is_empty() {
        Index::Covers(covers)
    } else {
        Index::Library { covers, confirmed }
    };
    serde_json::to_writer(&mut writer, &index)?;
    writer.flush()?;
    drop(writer);
    file.as_file().sync_all()?;
    before_publish(file.as_file())?;
    file.persist(root.join("index.json"))?;
    Ok(())
}

fn encode_cover(bytes: &[u8], side: u32) -> io::Result<Vec<u8>> {
    if bytes.len() as u64 > MAX_IMAGE_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(2048);
    limits.max_image_height = Some(2048);
    limits.max_alloc = Some(32 * 1024 * 1024);
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    reader.limits(limits);
    let mut image = reader.decode().map_err(io::Error::other)?;
    if image.width() > side || image.height() > side {
        image = image.resize(side, side, FilterType::Triangle);
    }
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 90)
        .encode_image(&image.into_rgb8())
        .map_err(io::Error::other)?;
    Ok(jpeg)
}

#[cfg(test)]
mod tests {
    use super::ArtCache;
    use image::{ImageFormat, RgbImage};
    use std::{fs, io::Cursor};
    use tempfile::tempdir;

    const DAY: u64 = 86_400;

    impl ArtCache {
        fn store(
            &mut self,
            album: &str,
            revision: &str,
            bytes: &[u8],
            played: u64,
        ) -> std::io::Result<()> {
            self.store_collected(
                super::LibraryCover::prepare(album, revision, bytes)?,
                played,
                None,
            )
        }
    }

    #[test]
    fn art_library_reserves_space_including_pending_replacements() {
        let available = 512 * 1024 * 1024 + 1024;
        assert!(super::check_space(available, 1024).is_ok());
        assert_eq!(
            super::check_space(available, 1025).unwrap_err().kind(),
            std::io::ErrorKind::StorageFull
        );
    }

    fn png(width: u32) -> Vec<u8> {
        let mut data = Cursor::new(Vec::new());
        RgbImage::new(width, 8)
            .write_to(&mut data, ImageFormat::Png)
            .unwrap();
        data.into_inner()
    }

    fn library_art(album: &str, revision: &str) -> super::LibraryCover {
        super::LibraryCover::prepare(album, revision, &png(8)).unwrap()
    }

    #[test]
    fn art_library_growing_reconciliation_rolls_back_below_reserve() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_owned();
        let mut cache = ArtCache::open(root.clone(), DAY, 90).unwrap();
        cache
            .import_batch(vec![library_art("a", "v1")], 0, DAY)
            .unwrap();
        cache.reconcile(&["a".into()].into(), DAY).unwrap();
        let original = fs::read(root.join("index.json")).unwrap();
        let ids = cache.ids();
        cache.free_space = |_| Ok(super::DISK_RESERVE - 1);
        assert!(
            matches!(cache.import_batch(vec![library_art("b", "v1")], 0, 2 * DAY),
            Err(error) if error.kind() == std::io::ErrorKind::StorageFull)
        );
        let next = ["b".into(), "c".into()].into();
        let error = cache.reconcile(&next, 2 * DAY).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::StorageFull);
        assert!(cache.member("a"));
        assert!(!cache.member("b"));
        assert_eq!(fs::read(root.join("index.json")).unwrap(), original);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
        let cache = ArtCache::open(root, 95 * DAY, 90).unwrap();
        assert_eq!(cache.ids(), ids);
        assert!(cache.member("a"));
        assert!(!cache.member("b"));
    }

    #[test]
    fn library_cache_late_foreground_admission_inherits_confirmed_membership() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_owned();
        let mut cache = ArtCache::open(root.clone(), DAY, 90).unwrap();
        // A completed listing can include albums whose images were unavailable during sync.
        cache
            .reconcile(&["a".into(), "b".into()].into(), DAY)
            .unwrap();
        assert_eq!(cache.stats(), (0, 0));
        let mut cache = ArtCache::open(root.clone(), 2 * DAY, 90).unwrap();
        cache
            .store_selected(library_art("a", "v1"), 2 * DAY)
            .unwrap();
        assert!(cache.member("a"));
        let mut cache = ArtCache::open(root.clone(), 95 * DAY, 90).unwrap();
        assert!(cache.has_revision("a", "v1"));
        cache.reconcile(&Default::default(), 96 * DAY).unwrap();
        cache.reconcile(&Default::default(), 97 * DAY).unwrap();
        assert_eq!(cache.age_start("a"), Some(96 * DAY));
        // The first removal also applies if admission itself trails that removal.
        let mut cache = ArtCache::open(root.clone(), 98 * DAY, 90).unwrap();
        cache
            .store_selected(library_art("b", "v1"), 98 * DAY)
            .unwrap();
        assert_eq!(cache.age_start("b"), Some(96 * DAY));
        let mut cache = ArtCache::open(root, 186 * DAY - 1, 90).unwrap();
        assert!(cache.has_revision("a", "v1"));
        assert!(cache.has_revision("b", "v1"));
        cache.prune(186 * DAY, 90, super::MAX_BYTES);
        assert_eq!(cache.stats(), (0, 0));
    }

    #[test]
    fn library_cache_paused_revision_preserves_newer_manual_save() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_owned();
        let mut cache = ArtCache::open(root.clone(), DAY, 90).unwrap();
        cache
            .store_collected(library_art("a", "paused"), 0, Some(DAY))
            .unwrap();
        cache.prune(91 * DAY, 90, super::MAX_BYTES);
        assert_eq!(cache.stats(), (0, 0));
        cache
            .store_selected(library_art("a", "manual"), 92 * DAY)
            .unwrap();
        // The day-93 revision still carries the original day-1 pause guard.
        cache
            .store_collected(library_art("a", "revised"), 0, Some(DAY))
            .unwrap();
        assert_eq!(cache.age_start("a"), Some(92 * DAY));
        assert_eq!(cache.album("a").unwrap().played, 0);
        let mut cache = ArtCache::open(root, 182 * DAY - 1, 90).unwrap();
        assert!(cache.has_revision("a", "revised"));
        cache.prune(182 * DAY, 90, super::MAX_BYTES);
        assert_eq!(cache.stats(), (0, 0));
    }

    #[test]
    fn library_cache_missing_file_frees_capacity_before_bulk_admission() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_owned();
        let mut cache = ArtCache::open(root.clone(), DAY, 90).unwrap();
        cache
            .import_batch(vec![library_art("a", "v1"), library_art("b", "v1")], 0, DAY)
            .unwrap();
        let stats = cache.stats();
        cache.prune(DAY, 90, stats.1);
        let id = cache.album("a").unwrap().id.clone();
        fs::remove_file(root.join(format!("{id}.jpg"))).unwrap();
        assert_eq!(cache.ids().len(), 1);
        let result = cache
            .import_batch(vec![library_art("c", "v1")], 0, 2 * DAY)
            .unwrap();
        assert_eq!(result.skipped, 0);
        assert_eq!(result.imported, 1);
        assert_eq!(cache.stats(), stats);
        let cache = ArtCache::open(root, 2 * DAY, 90).unwrap();
        assert_eq!(cache.stats(), stats);
        assert!(cache.has_revision("b", "v1"));
        assert!(cache.has_revision("c", "v1"));
    }

    #[test]
    fn library_cache_members_and_first_confirmed_absence_survive_restart() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_owned();
        let mut cache = ArtCache::open(root.clone(), DAY, 90).unwrap();
        cache.store("a", "v1", &png(8), DAY).unwrap();
        cache.reconcile(&["a".into()].into(), 2 * DAY).unwrap();
        cache
            .import_batch(
                vec![library_art("a", "v2"), library_art("b", "v1")],
                cache.version(),
                3 * DAY,
            )
            .unwrap();
        let mut cache = ArtCache::open(root.clone(), 91 * DAY, 90).unwrap();
        assert!(cache.has_revision("a", "v2"));
        assert!(cache.has_revision("b", "v1"));
        assert_eq!(
            cache
                .covers
                .iter()
                .find(|row| row.album == "a")
                .unwrap()
                .played,
            DAY
        );
        cache.reconcile(&Default::default(), 92 * DAY).unwrap();
        assert!(cache.touch("b", "v1", 100 * DAY));
        let mut cache = ArtCache::open(root.clone(), 101 * DAY, 90).unwrap();
        cache.reconcile(&Default::default(), 182 * DAY - 1).unwrap();
        assert_eq!(cache.stats().0, 2);
        cache.reconcile(&Default::default(), 182 * DAY).unwrap();
        assert!(!cache.has_revision("a", "v2"));
        assert!(cache.has_revision("b", "v1"));
        assert_eq!(ArtCache::open(root, 190 * DAY, 90).unwrap().stats(), (0, 0));
    }

    #[test]
    fn library_cache_bulk_stops_at_cap_and_foreground_hits_outrank_bulk() {
        assert_eq!(super::MAX_BYTES, 2_000_000_000);
        let dir = tempdir().unwrap();
        let mut cache = ArtCache::open(dir.path().to_owned(), DAY, 90).unwrap();
        cache
            .import_batch(vec![library_art("a", "v1"), library_art("b", "v1")], 0, DAY)
            .unwrap();
        let (count, bytes) = cache.stats();
        assert_eq!(count, 2);
        cache.prune(DAY, 90, bytes);
        let ids = cache.ids();
        let result = cache
            .import_batch(vec![library_art("c", "v1")], cache.version(), DAY)
            .unwrap();
        assert_eq!(result.skipped, 1);
        assert_eq!(result.imported, 0);
        assert_eq!(cache.ids(), ids);
        let version = cache.version();
        cache.pin_cached("a", "v1", 3).unwrap();
        cache
            .import_batch(vec![library_art("a", "stale")], version, DAY)
            .unwrap();
        assert!(cache.has_revision("a", "v1"));
        cache.store("c", "v1", &png(8), 2 * DAY).unwrap();
        assert_eq!(cache.stats(), (2, bytes));
        assert!(cache.has_revision("a", "v1"));
        assert!(cache.has_revision("c", "v1"));
        assert!(!cache.has_revision("b", "v1"));
    }

    #[test]
    fn library_cache_foreground_at_capacity_does_not_orphan_dropped_files() {
        let dir = tempdir().unwrap();
        let mut cache = ArtCache::open(dir.path().to_owned(), DAY, 90).unwrap();
        cache.store("a", "v1", &png(8), DAY).unwrap();
        let bytes = cache.stats().1;
        cache.prune(DAY, 90, bytes);
        cache.store_selected(library_art("b", "v1"), DAY).unwrap();
        assert!(cache.has_revision("b", "v1"));
        assert_eq!(cache.stats(), (1, bytes));
        assert!(cache.store("b", "v2", &png(512), 2 * DAY).is_err());
        assert!(cache.has_revision("b", "v1"));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn library_cache_old_index_stays_readable_and_rejoining_clears_absence() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_owned();
        let mut cache = ArtCache::open(root.clone(), DAY, 90).unwrap();
        cache.store("a", "v1", &png(8), DAY).unwrap();
        let index = root.join("index.json");
        let mut legacy: serde_json::Value =
            serde_json::from_slice(&fs::read(&index).unwrap()).unwrap();
        for key in ["added", "member", "removed", "bulk"] {
            legacy[0].as_object_mut().unwrap().remove(key);
        }
        fs::write(index, legacy.to_string()).unwrap();
        let mut cache = ArtCache::open(root, 2 * DAY, 90).unwrap();
        assert!(cache.has_revision("a", "v1"));
        let members = ["a".into()].into();
        cache.reconcile(&members, 3 * DAY).unwrap();
        cache.reconcile(&Default::default(), 4 * DAY).unwrap();
        cache.reconcile(&members, 5 * DAY).unwrap();
        cache.reconcile(&Default::default(), 6 * DAY).unwrap();
        cache.prune(96 * DAY - 1, 90, super::MAX_BYTES);
        assert!(cache.has_revision("a", "v1"));
        cache.prune(96 * DAY, 90, super::MAX_BYTES);
        assert_eq!(cache.stats(), (0, 0));
    }

    #[test]
    fn library_cache_atomic_batch_and_manifest_file_loss() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_owned();
        let mut cache = ArtCache::open(root.clone(), DAY, 90).unwrap();
        assert!(super::LibraryCover::prepare("a", "broken", b"bad").is_err());
        let result = cache
            .import_batch(
                vec![
                    library_art("a", "v1"),
                    library_art("a", "v1"),
                    library_art("b", "v1"),
                ],
                0,
                DAY,
            )
            .unwrap();
        assert_eq!(result.imported, 2);
        let ids = cache.ids();
        assert_eq!(cache.ids(), ids);
        fs::remove_file(root.join(format!("{}.jpg", ids[0]))).unwrap();
        assert_eq!(cache.ids(), &ids[1..]);
        fs::remove_file(root.join("index.json")).unwrap();
        fs::create_dir(root.join("index.json")).unwrap();
        assert!(
            cache
                .import_batch(
                    vec![library_art("a", "v2"), library_art("b", "v2")],
                    cache.version(),
                    2 * DAY
                )
                .is_err()
        );
        assert_eq!(cache.ids(), &ids[1..]);
        assert!(cache.read(&ids[1]).is_some());
        assert_eq!(fs::read_dir(root).unwrap().count(), 2);
    }

    #[test]
    fn art_cache_recovery() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("covers");
        fs::write(dir.path().join("connection.json"), b"private").unwrap();
        let played = 1_700_000_000;
        let expires = played + 90 * DAY;
        let mut cache = ArtCache::open(root.clone(), played, 90).unwrap();
        let fixture = include_bytes!("../../web/demo-cover.webp");
        cache.store("album", "revision", fixture, played).unwrap();
        let saved = cache.ids();
        assert_eq!(saved.len(), 1);
        assert!(!saved[0].contains("album"));
        assert!(cache.read("../connection.json").is_none());
        let bytes = cache.read(&saved[0]).unwrap();
        assert_eq!(image::guess_format(&bytes).unwrap(), ImageFormat::Jpeg);
        assert!(image::load_from_memory(&bytes).is_ok());
        drop(cache);

        let reopened = ArtCache::open(root.clone(), expires - 1, 90).unwrap();
        assert_eq!(reopened.ids(), saved);
        assert_eq!(reopened.read(&saved[0]).unwrap(), bytes);
        let mut cache = reopened;
        cache.prune(expires, 90, bytes.len() as u64);
        assert!(cache.ids().is_empty());
        assert!(cache.read(&saved[0]).is_none());
        assert!(ArtCache::open(root, expires, 90).unwrap().ids().is_empty());
    }

    #[test]
    fn revised_cover_replaces_old_id_and_only_a_matching_hit_renews_age() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_owned();
        let mut cache = ArtCache::open(root.clone(), DAY, 90).unwrap();
        cache.store("album", "v1", &png(8), DAY).unwrap();
        let old = cache.ids().remove(0);
        cache.store("album", "v2", &png(9), 2 * DAY).unwrap();
        assert_eq!(cache.ids().len(), 1);
        let new = cache.ids().remove(0);
        assert_ne!(new, old);
        assert!(cache.read(&old).is_none());
        assert!(!root.join(format!("{old}.jpg")).exists());
        assert!(cache.touch("album", "v2", 3 * DAY));
        assert!(!cache.touch("album", "v1", 4 * DAY));
        let mut cache = ArtCache::open(root, 92 * DAY, 90).unwrap();
        assert_eq!(cache.ids(), [new]);
        cache.prune(93 * DAY, 90, u64::MAX);
        assert!(cache.ids().is_empty());
    }

    #[test]
    fn byte_limit_evicts_least_recently_played_not_oldest_download() {
        let dir = tempdir().unwrap();
        let mut cache = ArtCache::open(dir.path().to_owned(), 1, 90).unwrap();
        let bytes = png(8);
        cache.store("a", "rev", &bytes, 1).unwrap();
        let saved = cache.ids();
        let limit = cache.read(&saved[0]).unwrap().len() as u64;
        cache.store("b", "rev", &bytes, 2).unwrap();
        assert_eq!(cache.ids().len(), 2);
        assert!(cache.touch("a", "rev", 3));
        cache.prune(3, 90, limit);
        assert_eq!(cache.ids(), saved);
        cache.prune(3, 90, limit - 1);
        assert!(cache.ids().is_empty());
    }

    #[test]
    fn age_changes_apply_to_writes_and_expiry_survives_index_write_failure() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_owned();
        let mut cache = ArtCache::open(root.clone(), DAY, 90).unwrap();
        cache.store("a", "rev", &png(8), DAY).unwrap();
        let old = cache.ids().remove(0);
        cache.prune(DAY, 1, super::MAX_BYTES);
        cache.store("b", "rev", &png(8), 2 * DAY).unwrap();
        assert_eq!(cache.ids().len(), 1);
        assert!(cache.read(&old).is_none());
        fs::remove_file(root.join("index.json")).unwrap();
        fs::create_dir(root.join("index.json")).unwrap();
        cache.prune(3 * DAY, 1, super::MAX_BYTES);
        assert!(cache.ids().is_empty());
    }

    #[test]
    fn invalid_or_oversized_input_and_failed_writes_preserve_previous_cover() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_owned();
        let mut cache = ArtCache::open(root.clone(), 1, 90).unwrap();
        cache.store("album", "rev", &png(8), 1).unwrap();
        let saved = cache.ids();
        assert!(cache.store("album", "bad", b"not art", 2).is_err());
        assert!(cache.store("album", "huge", &png(32_768), 2).is_err());
        fs::remove_file(root.join("index.json")).unwrap();
        fs::create_dir(root.join("index.json")).unwrap();
        assert!(cache.store("album", "new", &png(9), 2).is_err());
        assert_eq!(cache.ids(), saved);
        assert!(cache.read(&saved[0]).is_some());
        assert_eq!(fs::read_dir(root).unwrap().count(), 2);
    }

    #[test]
    fn broken_files_and_malformed_index_recover_without_serving_orphans() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_owned();
        let mut cache = ArtCache::open(root.clone(), 1, 90).unwrap();
        cache.store("a", "rev", &png(8), 1).unwrap();
        let id = cache.ids().remove(0);
        let path = root.join(format!("{id}.jpg"));
        let mut corrupt = cache.read(&id).unwrap();
        corrupt[0] = 0;
        fs::write(&path, corrupt).unwrap();
        assert!(cache.read(&id).is_none());
        assert!(!cache.has_revision("a", "rev"));
        assert!(cache.ids().is_empty());
        let result = cache
            .import_batch(vec![library_art("a", "rev")], cache.version(), 2)
            .unwrap();
        assert_eq!(result.imported, 1);
        let id = cache.ids().remove(0);
        assert!(cache.read(&id).is_some());
        let path = root.join(format!("{id}.jpg"));
        fs::write(&path, b"truncated").unwrap();
        assert!(cache.read(&id).is_none());
        assert!(!cache.touch("a", "rev", 2));
        let mut cache = ArtCache::open(root.clone(), 2, 90).unwrap();
        assert!(cache.ids().is_empty());
        assert!(!path.exists());
        cache.store("a", "rev", &png(8), 2).unwrap();
        let id = cache.ids().remove(0);
        fs::write(root.join("index.json"), b"[").unwrap();
        fs::write(root.join(".tmpUnfinished"), b"partial").unwrap();
        let cache = ArtCache::open(root.clone(), 3, 90).unwrap();
        assert!(cache.ids().is_empty());
        assert!(cache.read(&id).is_none());
        assert!(!root.join(format!("{id}.jpg")).exists());
        assert!(!root.join(".tmpUnfinished").exists());
    }
}
