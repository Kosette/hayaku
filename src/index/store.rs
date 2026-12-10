use memmap2::Mmap;
use rkyv::{Archive, Deserialize, Serialize, rancor};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

/// 16-byte aligned magic header so `&mmap[HEADER_LEN..]` satisfies rkyv alignment requirements.
const MAGIC_HEADER: &[u8; 16] = b"HKIDX001\0\0\0\0\0\0\0\0";
const HEADER_LEN: usize = 16;

#[derive(Debug, Clone, Archive, Serialize, Deserialize)]
pub struct BucketIndex {
    pub buckets: Vec<IndexedBucket>,
}

#[derive(Debug, Clone, Archive, Serialize, Deserialize)]
pub struct IndexedBucket {
    pub name: String,
    pub head_oid: String,
    pub dir_mtime_secs: u64,
    pub dir_mtime_nanos: u32,
    pub remote_url: Option<String>,
    pub last_updated_unix: Option<i64>,
    pub apps: Vec<IndexedApp>,
}

#[derive(Debug, Clone, Archive, Serialize, Deserialize)]
pub struct IndexedApp {
    pub name: String,
    pub version: String,
    pub description: String,
    pub bins: Vec<String>,
}

/// Zero-copy handle to either an mmap'd index file or a freshly serialized aligned buffer.
pub enum IndexBuffer {
    Mmap(Mmap),
    Owned(rkyv::util::AlignedVec),
}

impl IndexBuffer {
    pub fn as_archived(&self) -> Option<&ArchivedBucketIndex> {
        let bytes = match self {
            Self::Mmap(m) => {
                if m.len() <= HEADER_LEN || &m[..HEADER_LEN] != MAGIC_HEADER {
                    return None;
                }
                &m[HEADER_LEN..]
            }
            Self::Owned(v) => v.as_slice(),
        };
        rkyv::access::<ArchivedBucketIndex, rancor::Error>(bytes).ok()
    }
}

/// Attempt to memory-map and validate an existing binary index cache in < 1ms.
pub fn load_mmap_index(path: &Path) -> Option<IndexBuffer> {
    let file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len <= HEADER_LEN as u64 {
        return None;
    }
    // Safety: index files are always updated via atomic write-to-temp + rename,
    // never mutated in place.
    let mmap = unsafe { Mmap::map(&file).ok()? };
    if &mmap[..HEADER_LEN] != MAGIC_HEADER {
        return None;
    }
    // Validate bytecheck eagerly once so subsequent accesses are guaranteed valid.
    rkyv::access::<ArchivedBucketIndex, rancor::Error>(&mmap[HEADER_LEN..]).ok()?;
    Some(IndexBuffer::Mmap(mmap))
}

/// Serialize a `BucketIndex` to an aligned buffer and atomically persist it to disk.
pub fn save_index_atomic(path: &Path, index: &BucketIndex) -> Option<IndexBuffer> {
    let bytes = rkyv::to_bytes::<rancor::Error>(index).ok()?;

    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }

    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let tmp_path = path.with_extension(format!("bin.{pid}.{nanos}.tmp"));

    if let Ok(mut f) = File::create(&tmp_path) {
        if f.write_all(MAGIC_HEADER).is_ok() && f.write_all(&bytes).is_ok() && f.flush().is_ok() {
            drop(f);
            let _ = fs::rename(&tmp_path, path);
        } else {
            drop(f);
            let _ = fs::remove_file(&tmp_path);
        }
    }

    Some(IndexBuffer::Owned(bytes))
}
