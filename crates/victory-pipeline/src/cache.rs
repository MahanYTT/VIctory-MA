use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};

use crate::Converter;

/// Identifies one conversion result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CacheKey(blake3::Hash);

impl CacheKey {
    pub fn new(converter: &dyn Converter, input: &[u8]) -> Self {
        Self::for_version(converter.id(), converter.version(), input)
    }

    /// The same key for callers that consume their conversion in memory.
    pub fn for_version(id: &str, version: u32, input: &[u8]) -> Self {
        Self::for_version_parts(id, version, &[input])
    }

    /// Streaming equivalent of [`Self::for_version`] hashing `parts` in order
    /// without allocating a concatenated intermediate buffer.
    pub fn for_version_parts(id: &str, version: u32, parts: &[&[u8]]) -> Self {
        let mut h = blake3::Hasher::new();
        h.update(id.as_bytes());
        h.update(&[0]);
        h.update(&version.to_le_bytes());
        for part in parts {
            h.update(part);
        }
        CacheKey(h.finalize())
    }

    /// Wraps a finalized BLAKE3 digest directly (for callers reusing a
    /// pre-seeded [`blake3::Hasher`] prefix).
    pub fn from_hash(hash: blake3::Hash) -> Self {
        CacheKey(hash)
    }

    /// The raw digest identifying this conversion.
    pub fn as_bytes(&self) -> &[u8; 32] {
        self.0.as_bytes()
    }

    pub fn to_hex(&self) -> String {
        self.0.to_hex().to_string()
    }
}

/// Content-addressed store under the user's cache directory.
#[derive(Debug, Clone)]
pub struct Cache {
    root: PathBuf,
    shards_ready: Arc<[AtomicU64; 4]>,
}

impl Cache {
    /// Opens (creating) a cache at `root`. Refuses locations inside the repo.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        victory_core::ensure_outside_repo(&root)?;
        std::fs::create_dir_all(&root).with_context(|| format!("creating {}", root.display()))?;
        Ok(Cache {
            root,
            shards_ready: Arc::new([const { AtomicU64::new(0) }; 4]),
        })
    }

    pub fn path_for(&self, key: &CacheKey) -> PathBuf {
        let hex = key.0.to_hex();
        let hex = hex.as_str();
        let mut path = std::ffi::OsString::with_capacity(self.root.as_os_str().len() + 66);
        path.push(self.root.as_os_str());
        let root_bytes = self.root.as_os_str().as_encoded_bytes();
        if !root_bytes.is_empty() && !matches!(root_bytes.last(), Some(b'/' | b'\\')) {
            path.push(std::path::MAIN_SEPARATOR_STR);
        }
        path.push(&hex[..2]);
        path.push(std::path::MAIN_SEPARATOR_STR);
        path.push(&hex[2..]);
        PathBuf::from(path)
    }

    fn ensure_shard(&self, shard: u8, dir: &Path) -> std::io::Result<()> {
        let word = (shard >> 6) as usize;
        let bit = 1u64 << (shard & 63);
        if self.shards_ready[word].load(Ordering::Acquire) & bit != 0 {
            return Ok(());
        }
        std::fs::create_dir_all(dir)?;
        self.shards_ready[word].fetch_or(bit, Ordering::Release);
        Ok(())
    }

    /// Returns the cached output for `input`, converting it first if needed.
    pub fn get_or_convert(&self, converter: &dyn Converter, input: &[u8]) -> Result<PathBuf> {
        let looking = victory_tracy::zone!("cache: look up");
        let key = CacheKey::new(converter, input);
        let path = self.path_for(&key);
        let found = path.is_file();
        drop(looking);
        if found {
            tracing::trace!(converter = converter.id(), key = %key.0.to_hex(), "cache: hit");
            return Ok(path);
        }
        let output = converter
            .convert(input)
            .with_context(|| format!("converter {} v{}", converter.id(), converter.version()))?;
        self.store_at(key.as_bytes()[0], &path, &output)?;
        Ok(path)
    }

    /// Atomically publish a completed conversion at a precomputed `path`
    /// belonging to first-byte `shard`.
    pub fn store_at(&self, shard: u8, path: &Path, output: &[u8]) -> Result<()> {
        let _zone = victory_tracy::zone!("cache: write");
        let dir = path.parent().expect("hashed path has a parent");
        self.ensure_shard(shard, dir)?;
        // Write-then-rename so readers never see partial output.
        let tmp = tempfile_in(dir);
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(f) => f,
            Err(_) => {
                // Shard directory may have been removed externally; reset bit and retry once.
                let word = (shard >> 6) as usize;
                let bit = 1u64 << (shard & 63);
                self.shards_ready[word].fetch_and(!bit, Ordering::Release);
                self.ensure_shard(shard, dir)?;
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&tmp)?
            }
        };
        let written = file.write_all(output);
        drop(file);
        if let Err(error) = written.and_then(|()| std::fs::rename(&tmp, path)) {
            let _ = std::fs::remove_file(&tmp);
            // Windows can refuse replacement while another writer's result
            // is open for reading. Only identical contents settle that race.
            if !file_matches(path, output) {
                return Err(error.into());
            }
        }
        Ok(())
    }

    /// Atomically publish a completed conversion. The caller retains its output
    /// even on failure. Adapted from optimizer v0.1.1 by @frizzynero (nerofrizzy),
    /// GPL-3.0-or-later.
    pub fn store(&self, key: &CacheKey, output: &[u8]) -> Result<()> {
        let path = self.path_for(key);
        self.store_at(key.as_bytes()[0], &path, output)
    }
}

fn file_matches(path: &Path, expected: &[u8]) -> bool {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if !meta.is_file() || meta.len() != expected.len() as u64 {
        return false;
    }
    let mut buf = [0u8; 8192];
    let mut remaining = expected;
    while !remaining.is_empty() {
        let want = remaining.len().min(buf.len());
        match file.read(&mut buf[..want]) {
            Ok(0) | Err(_) => return false,
            Ok(n) => {
                if buf[..n] != remaining[..n] {
                    return false;
                }
                remaining = &remaining[n..];
            }
        }
    }
    matches!(file.read(&mut buf[..1]), Ok(0))
}

fn tempfile_in(dir: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(".tmp-{}-{n}", std::process::id()))
}

#[cfg(test)]
mod tests {
    use super::{Cache, CacheKey};
    use crate::Converter;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Reverses its input, counting the runs; fails on an empty input.
    struct Reverse {
        id: &'static str,
        version: u32,
        runs: AtomicUsize,
    }

    impl Reverse {
        fn new(id: &'static str, version: u32) -> Self {
            Reverse {
                id,
                version,
                runs: AtomicUsize::new(0),
            }
        }

        fn runs(&self) -> usize {
            self.runs.load(Ordering::Relaxed)
        }
    }

    impl Converter for Reverse {
        fn id(&self) -> &'static str {
            self.id
        }

        fn version(&self) -> u32 {
            self.version
        }

        fn convert(&self, input: &[u8]) -> anyhow::Result<Vec<u8>> {
            self.runs.fetch_add(1, Ordering::Relaxed);
            anyhow::ensure!(!input.is_empty(), "nothing to reverse");
            Ok(input.iter().rev().copied().collect())
        }
    }

    /// A fresh cache root outside the source tree, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("victory-cache-{name}-{}", std::process::id()));
            std::fs::create_dir(&dir).unwrap();
            Scratch(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Every file below `dir`, relative to it.
    fn files(dir: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(next) = pending.pop() {
            for entry in std::fs::read_dir(&next).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    found.push(path.strip_prefix(dir).unwrap().to_path_buf());
                }
            }
        }
        found
    }

    #[test]
    fn the_key_depends_on_the_converter_its_version_and_the_input() {
        let key = CacheKey::new(&Reverse::new("a", 1), b"input");
        assert_eq!(key, CacheKey::for_version("a", 1, b"input"));
        assert_eq!(key, CacheKey::for_version_parts("a", 1, &[b"in", b"", b"put"]));
        assert_eq!(key.0, blake3::hash(b"a\0\x01\0\0\0input"));
        assert_eq!(key, CacheKey::new(&Reverse::new("a", 1), b"input"));
        assert_ne!(key, CacheKey::new(&Reverse::new("b", 1), b"input"));
        assert_ne!(key, CacheKey::new(&Reverse::new("a", 2), b"input"));
        assert_ne!(key, CacheKey::new(&Reverse::new("a", 1), b"inpu"));
        // The id ends where the input begins.
        assert_ne!(
            CacheKey::new(&Reverse::new("ab", 1), b""),
            CacheKey::new(&Reverse::new("a", 1), b"b")
        );
        assert_eq!(key.to_hex().len(), 64);
    }

    #[test]
    fn failed_rename_cleans_up_and_the_next_store_can_publish() {
        let scratch = Scratch::new("rename");
        let cache = Cache::open(&scratch.0).unwrap();
        let reverse = Reverse::new("reverse", 1);
        let key = CacheKey::new(&reverse, b"input");
        let path = cache.path_for(&key);
        std::fs::create_dir_all(&path).unwrap();
        assert!(cache.get_or_convert(&reverse, b"input").is_err());
        assert!(files(&scratch.0).is_empty());
        std::fs::remove_dir(&path).unwrap();
        cache.store(&key, b"tupni").unwrap();
        assert_eq!(cache.get_or_convert(&reverse, b"input").unwrap(), path);
        assert_eq!(reverse.runs(), 1);
        assert_eq!(std::fs::read(path).unwrap(), b"tupni");
    }

    #[cfg(windows)]
    #[test]
    fn a_locked_destination_only_counts_as_published_for_identical_bytes() {
        use std::os::windows::fs::OpenOptionsExt;

        let scratch = Scratch::new("locked");
        let cache = Cache::open(&scratch.0).unwrap();
        let key = CacheKey::for_version("reverse", 1, b"input");
        cache.store(&key, b"tupni").unwrap();
        let path = cache.path_for(&key);
        let _reader = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1) // FILE_SHARE_READ without FILE_SHARE_DELETE
            .open(&path)
            .unwrap();
        cache.store(&key, b"tupni").unwrap();
        assert!(cache.store(&key, b"other").is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"tupni");
        assert_eq!(files(&scratch.0).len(), 1);
    }

    #[test]
    fn an_output_is_stored_under_its_key_and_converted_once() {
        let scratch = Scratch::new("once");
        let cache = Cache::open(&scratch.0).unwrap();
        let reverse = Reverse::new("reverse", 1);

        let path = cache.get_or_convert(&reverse, b"abc").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"cba");
        let hex = CacheKey::new(&reverse, b"abc").to_hex();
        assert_eq!(path, scratch.0.join(&hex[..2]).join(&hex[2..]));
        assert_eq!(path, cache.path_for(&CacheKey::new(&reverse, b"abc")));

        assert_eq!(cache.get_or_convert(&reverse, b"abc").unwrap(), path);
        assert_eq!(reverse.runs(), 1, "the second call is a hit");

        let other = cache.get_or_convert(&reverse, b"abd").unwrap();
        assert_ne!(other, path);
        assert_eq!(std::fs::read(&other).unwrap(), b"dba");
        // A new version converts again and leaves the old output alone.
        let newer = Reverse::new("reverse", 2);
        assert_ne!(cache.get_or_convert(&newer, b"abc").unwrap(), path);
        assert_eq!(newer.runs(), 1);
        assert_eq!(
            files(&scratch.0).len(),
            3,
            "outputs only, no temporary files"
        );
    }

    #[test]
    fn a_failed_conversion_stores_nothing_and_is_tried_again() {
        let scratch = Scratch::new("failed");
        let cache = Cache::open(&scratch.0).unwrap();
        let reverse = Reverse::new("reverse", 7);

        let error = cache.get_or_convert(&reverse, b"").unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "converter reverse v7: nothing to reverse"
        );
        assert!(cache.get_or_convert(&reverse, b"").is_err());
        assert_eq!(reverse.runs(), 2);
        assert_eq!(files(&scratch.0), Vec::<PathBuf>::new());
    }

    #[test]
    fn an_empty_output_is_a_hit_too() {
        struct Nothing(AtomicUsize);
        impl Converter for Nothing {
            fn id(&self) -> &'static str {
                "nothing"
            }
            fn version(&self) -> u32 {
                0
            }
            fn convert(&self, _: &[u8]) -> anyhow::Result<Vec<u8>> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Ok(Vec::new())
            }
        }
        let scratch = Scratch::new("empty");
        let cache = Cache::open(&scratch.0).unwrap();
        let nothing = Nothing(AtomicUsize::new(0));
        let path = cache.get_or_convert(&nothing, b"x").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"");
        assert_eq!(cache.get_or_convert(&nothing, b"x").unwrap(), path);
        assert_eq!(nothing.0.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn threads_converting_the_same_input_all_get_the_whole_output() {
        let scratch = Scratch::new("threads");
        let cache = Cache::open(&scratch.0).unwrap();
        let reverse = Reverse::new("reverse", 1);
        let input: Vec<_> = (0..=255u8).cycle().take(1 << 16).collect();
        let expected: Vec<_> = input.iter().rev().copied().collect();
        let start = std::sync::Barrier::new(8);

        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    start.wait();
                    let path = cache.get_or_convert(&reverse, &input).unwrap();
                    assert_eq!(std::fs::read(path).unwrap(), expected);
                });
            }
        });
        assert_eq!(files(&scratch.0).len(), 1);
    }

    #[test]
    fn a_cache_inside_the_source_tree_is_refused_and_not_created() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("victory-cache-test-refused");
        assert!(Cache::open(&root).is_err());
        assert!(!root.exists());
    }
}
