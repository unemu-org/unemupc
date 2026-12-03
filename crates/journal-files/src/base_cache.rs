// SPDX-License-Identifier: AGPL-3.0-or-later
//! Best-effort host cache of immutable disk identities; machine-files.md
//! § Verified base hash cache. This never changes the journal's SHA-256 binding.

use crate::{Header, VerifiedBase};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Write},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const MAGIC: &[u8] = b"unemupc-base-index 1\n";
const MAX_ENTRIES: usize = 4096;
const ENTRY_LEN: usize = 7 * 8 + 8 + 4 + 32;
const MAX_BYTES: usize = MAGIC.len() + MAX_ENTRIES * ENTRY_LEN + 32;
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq, Eq)]
struct Key([u64; 7]);

impl Key {
    fn from_metadata(metadata: &Metadata) -> Option<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let key = Self([
                metadata.dev(),
                metadata.ino(),
                metadata.len(),
                u64::try_from(metadata.mtime()).ok()?,
                u64::try_from(metadata.mtime_nsec()).ok()?,
                u64::try_from(metadata.ctime()).ok()?,
                u64::try_from(metadata.ctime_nsec()).ok()?,
            ]);
            key.strong().then_some(key)
        }
        #[cfg(not(unix))]
        {
            let _ = metadata;
            None
        }
    }

    fn strong(&self) -> bool {
        self.0[0] != 0
            && self.0[1] != 0
            && (1..1_000_000_000).contains(&self.0[4])
            && (1..1_000_000_000).contains(&self.0[6])
    }

    fn settled_at(&self, hashed_at: SystemTime) -> bool {
        [3, 5].into_iter().all(|i| {
            UNIX_EPOCH
                .checked_add(Duration::new(self.0[i], self.0[i + 1] as u32))
                .and_then(|time| hashed_at.duration_since(time).ok())
                .is_some_and(|age| age > Duration::from_secs(2))
        })
    }
}

#[derive(Clone)]
struct Entry {
    key: Key,
    hashed_at: SystemTime,
    digest: [u8; 32],
}

/// Verify an open base, optionally reusing a persistent metadata-validated digest.
/// `None` always hashes. Cache I/O failures fall back to full verification; pins
/// must still be compared by the caller. Only host preparation calls this seam.
pub fn verify(file: File, index: Option<&Path>) -> io::Result<VerifiedBase> {
    verify_at(file, index, SystemTime::now(), local_filesystem)
}

fn verify_at(
    file: File,
    index: Option<&Path>,
    hashed_at: SystemTime,
    local: impl FnOnce(&File) -> bool,
) -> io::Result<VerifiedBase> {
    let metadata = file.metadata()?;
    let eligible = index
        .filter(|_| metadata.is_file() && no_write_permissions(&metadata) && local(&file))
        .zip(Key::from_metadata(&metadata))
        .filter(|(_, key)| key.settled_at(hashed_at));
    let Some((index, key)) = eligible else {
        return VerifiedBase::from_file(file);
    };
    // A caller-selected index must never replace a base or one of its aliases.
    if fs::metadata(index)
        .ok()
        .and_then(|metadata| Key::from_metadata(&metadata))
        .is_some_and(|candidate| candidate.0[..2] == key.0[..2])
    {
        return VerifiedBase::from_file(file);
    }
    let mut entries = load(index).unwrap_or_default();
    if let Some(entry) = entries.iter().find(|entry| entry.key == key) {
        return VerifiedBase::from_verified_file(
            file,
            Header {
                base_length: metadata.len(),
                base_digest: entry.digest,
                anchor_generation: 0,
            },
            metadata,
        );
    }
    let base = VerifiedBase::from_file(file)?;
    // The full verifier checks the same descriptor after hashing. Do not retain
    // a digest if a write fell between our metadata sample and that verifier.
    if base
        .metadata()
        .filter(|metadata| no_write_permissions(metadata))
        .and_then(Key::from_metadata)
        .as_ref()
        == Some(&key)
    {
        entries.retain(|entry| entry.key.0[..2] != key.0[..2]);
        entries.push(Entry {
            key,
            hashed_at,
            digest: base.identity().base_digest,
        });
        entries.sort_by_key(|entry| entry.hashed_at);
        let excess = entries.len().saturating_sub(MAX_ENTRIES);
        entries.drain(..excess);
        let _ = save(index, &entries);
    }
    Ok(base)
}

fn no_write_permissions(metadata: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // Already-dirty shared mappings can change bytes without new timestamps.
        // Read-only permissions exclude new normal writers, but not old mappings.
        metadata.mode() & 0o222 == 0
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        false
    }
}

// Only known persistent local filesystems qualify. Remote metadata can be stale;
// memory-backed, userspace and unknown filesystems do not meet the cache policy.
#[cfg(any(target_os = "macos", test))]
fn macos_local(name: &[u8]) -> bool {
    matches!(name, b"apfs" | b"hfs" | b"ufs")
}
#[cfg(any(target_os = "linux", test))]
fn linux_local(kind: u64) -> bool {
    matches!(
        kind,
        0xef53 | 0x58465342 | 0x9123683e | 0x2fc12fc1 | 0xf2f52010
    )
}

fn local_filesystem(file: &File) -> bool {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use std::os::fd::AsRawFd;
        let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: fstatfs writes this struct on success; the descriptor remains open.
        if unsafe { libc::fstatfs(file.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
            return false;
        }
        // SAFETY: the successful call initialized the structure above.
        let stat = unsafe { stat.assume_init() };
        #[cfg(target_os = "macos")]
        {
            let name: Vec<u8> = stat
                .f_fstypename
                .iter()
                .map(|&c| c as u8)
                .take_while(|&c| c != 0)
                .collect();
            macos_local(&name)
        }
        #[cfg(target_os = "linux")]
        {
            linux_local(stat.f_type as u64)
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = file;
        false
    }
}

fn load(path: &Path) -> Option<Vec<Entry>> {
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() < MAGIC.len() + 32 || bytes.len() > MAX_BYTES || !bytes.starts_with(MAGIC) {
        return None;
    }
    let (payload, checksum) = bytes.split_at(bytes.len() - 32);
    if Sha256::digest(payload).as_slice() != checksum {
        return None;
    }
    let (records, remainder) = payload[MAGIC.len()..].as_chunks::<ENTRY_LEN>();
    if !remainder.is_empty() {
        return None;
    }
    records
        .iter()
        .map(|record| {
            let mut fields = [0; 7];
            for (field, bytes) in fields.iter_mut().zip(record[..56].as_chunks::<8>().0) {
                *field = u64::from_le_bytes(*bytes);
            }
            let key = Key(fields);
            let seconds = u64::from_le_bytes(record[56..64].try_into().ok()?);
            let nanos = u32::from_le_bytes(record[64..68].try_into().ok()?);
            if nanos >= 1_000_000_000 {
                return None;
            }
            let hashed_at = UNIX_EPOCH.checked_add(Duration::new(seconds, nanos))?;
            if !key.strong() || !key.settled_at(hashed_at) {
                return None;
            }
            Some(Entry {
                key,
                hashed_at,
                digest: record[68..100].try_into().ok()?,
            })
        })
        .collect()
}

fn save(path: &Path, entries: &[Entry]) -> io::Result<()> {
    let mut bytes = MAGIC.to_vec();
    for entry in entries {
        for field in entry.key.0 {
            bytes.extend_from_slice(&field.to_le_bytes());
        }
        let time = entry
            .hashed_at
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?;
        bytes.extend_from_slice(&time.as_secs().to_le_bytes());
        bytes.extend_from_slice(&time.subsec_nanos().to_le_bytes());
        bytes.extend_from_slice(&entry.digest);
    }
    let checksum = Sha256::digest(&bytes);
    bytes.extend_from_slice(&checksum);
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let (temp, mut file) = loop {
        let temp = parent.join(format!(
            ".base-index-{}-{}.tmp",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&temp) {
            Ok(file) => break (temp, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    let result = (|| {
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

#[cfg(all(test, unix))]
mod tests;
