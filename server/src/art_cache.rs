use std::{
    cmp::Reverse,
    collections::HashSet,
    fs,
    io::{self, Cursor, Read, Write},
    path::{Path, PathBuf},
};

use image::{ImageReader, Limits, codecs::jpeg::JpegEncoder, imageops::FilterType};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::settings;

pub const MAX_BYTES: u64 = 500_000_000;
const MAX_IMAGE_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Clone, Serialize, Deserialize)]
struct Cover {
    album: String,
    revision: String,
    id: String,
    // Only in-flight downloads need to observe imports and successful cache-hit pins.
    #[serde(skip)]
    selection: u64,
    // An explicit pin also supersedes playback still queued behind a different album.
    #[serde(skip)]
    pinned_through: u64,
    played: u64,
    size: u64,
    digest: String,
}

impl Cover {
    fn path(&self, root: &Path) -> PathBuf {
        root.join(format!("{}.jpg", self.id))
    }

    fn present(&self, root: &Path) -> bool {
        self.id.len() == 32
            && self.id.bytes().all(|byte| byte.is_ascii_hexdigit())
            && (1..=MAX_IMAGE_BYTES).contains(&self.size)
            && fs::symlink_metadata(self.path(root))
                .is_ok_and(|file| file.is_file() && file.len() == self.size)
    }
}

/// Synchronous store for one connection. Call from a blocking worker, not the async executor.
pub struct ArtCache {
    root: PathBuf,
    days: u32,
    covers: Vec<Cover>,
    version: u64,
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
        let mut covers: Vec<Cover> = match fs::read(&index) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        covers.sort_by_key(|cover| Reverse(cover.played));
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
            settings::save(&index, &covers)?;
        }
        let mut cache = Self {
            root,
            days,
            covers,
            version: 0,
        };
        cache.prune(now, days, MAX_BYTES);
        Ok(cache)
    }

    pub fn store(
        &mut self,
        album: &str,
        revision: &str,
        bytes: &[u8],
        played: u64,
    ) -> io::Result<()> {
        let jpeg = encode_cover(bytes, 800)?;
        let cover = Cover {
            album: album.to_owned(),
            revision: revision.to_owned(),
            id: Uuid::new_v4().simple().to_string(),
            selection: self.version + 1,
            pinned_through: 0,
            played,
            size: jpeg.len() as u64,
            digest: format!("{:x}", Sha256::digest(&jpeg)),
        };
        let path = cover.path(&self.root);
        let mut file = tempfile::NamedTempFile::new_in(&self.root)?;
        file.write_all(&jpeg)?;
        file.as_file().sync_all()?;
        file.persist(&path)?;

        if let Err(error) = self.commit(cover) {
            let _ = fs::remove_file(path);
            return Err(error);
        }
        self.version += 1;
        Ok(())
    }

    fn matching(&self, album: &str, revision: &str) -> Option<usize> {
        let index = self
            .covers
            .iter()
            .position(|cover| cover.album == album && cover.revision == revision)?;
        self.read(&self.covers[index].id)?;
        Some(index)
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn superseded(&self, album: &str, since: u64) -> bool {
        // Eviction is not a competing selection, nor is an import for another album.
        self.covers
            .iter()
            .any(|cover| cover.album == album && cover.selection > since)
    }

    pub fn pinned_after(&self, album: &str, sequence: u64) -> bool {
        self.covers
            .iter()
            .any(|cover| cover.album == album && sequence <= cover.pinned_through)
    }

    pub fn pin_cached(&mut self, album: &str, revision: &str, observations: u64) -> Option<String> {
        let index = self.matching(album, revision)?;
        self.version += 1;
        let cover = &mut self.covers[index];
        cover.selection = self.version;
        cover.pinned_through = observations;
        Some(cover.id.clone())
    }

    pub fn touch(&mut self, album: &str, revision: &str, played: u64) -> bool {
        let Some(index) = self.matching(album, revision) else {
            return false;
        };
        let cover = &self.covers[index];
        if played <= cover.played {
            return true;
        }
        let mut renewed = cover.clone();
        renewed.played = played;
        self.commit(renewed).is_ok()
    }

    fn commit(&mut self, cover: Cover) -> io::Result<()> {
        let played = cover.played;
        let mut next = self.covers.clone();
        let replaced = next
            .iter()
            .position(|old| old.album == cover.album)
            .map(|index| next.remove(index))
            .filter(|old| old.id != cover.id);
        next.insert(0, cover);
        next.sort_by_key(|cover| Reverse(cover.played));
        let removed = next.split_off(retained_count(&next, played, self.days, MAX_BYTES));
        // Keep the previous revision usable until the new index is committed.
        settings::save(&self.root.join("index.json"), &next)?;
        for old in removed.into_iter().chain(replaced) {
            let _ = fs::remove_file(old.path(&self.root));
        }
        self.covers = next;
        Ok(())
    }

    pub fn prune(&mut self, now: u64, days: u32, limit: u64) {
        self.days = days;
        let keep = retained_count(&self.covers, now, days, limit.min(MAX_BYTES));
        if keep < self.covers.len() {
            // Expired covers must become inaccessible even when the index cannot be written.
            let removed = self.covers.split_off(keep);
            let _ = settings::save(&self.root.join("index.json"), &self.covers);
            for cover in removed {
                let _ = fs::remove_file(cover.path(&self.root));
            }
        }
    }

    pub fn ids(&self) -> Vec<String> {
        self.covers
            .iter()
            .filter(|cover| cover.present(&self.root))
            .map(|cover| cover.id.clone())
            .collect()
    }

    pub fn thumbnail(&self, id: &str) -> Option<Vec<u8>> {
        encode_cover(&self.read(id)?, 160).ok()
    }

    pub fn read(&self, id: &str) -> Option<Vec<u8>> {
        let cover = self.covers.iter().find(|cover| cover.id == id)?;
        if !cover.present(&self.root) {
            return None;
        }
        let mut bytes = Vec::new();
        fs::File::open(cover.path(&self.root))
            .ok()?
            .take(cover.size + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        (format!("{:x}", Sha256::digest(&bytes)) == cover.digest).then_some(bytes)
    }
}

// Newest first: once either bound is reached, all remaining covers are evicted.
fn retained_count(covers: &[Cover], now: u64, days: u32, limit: u64) -> usize {
    let mut total = 0;
    covers
        .iter()
        .take_while(|cover| {
            total += cover.size;
            total <= limit && now.saturating_sub(cover.played) < u64::from(days) * 86_400
        })
        .count()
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

    fn png(width: u32) -> Vec<u8> {
        let mut data = Cursor::new(Vec::new());
        RgbImage::new(width, 8)
            .write_to(&mut data, ImageFormat::Png)
            .unwrap();
        data.into_inner()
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
