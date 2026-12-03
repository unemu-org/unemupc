// SPDX-License-Identifier: AGPL-3.0-or-later
use super::*;
use crate::{overlay::HASH_PASSES, SectorSource};
use std::os::unix::fs::{MetadataExt, PermissionsExt};

struct Temp(std::path::PathBuf);
impl Temp {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "base-cache-test-{}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        fs::write(path.join("base"), [1; 512]).unwrap();
        let temp = Self(path);
        temp.set_mode(0o444);
        temp
    }
    fn set_mode(&self, mode: u32) {
        fs::set_permissions(self.0.join("base"), fs::Permissions::from_mode(mode)).unwrap();
    }
    fn cache_key(&self) -> Option<Key> {
        let key = Key::from_metadata(&self.open().metadata().unwrap());
        if key.is_none() {
            let before = passes();
            self.verify();
            self.verify();
            assert_eq!(passes(), before + 2);
            assert!(!self.index().exists());
            eprintln!("cache bypassed: filesystem timestamps or identity are too coarse");
        }
        key
    }
    fn wait_for_timestamp_tick(&self, original: &Metadata) {
        let probe = self.0.join("timestamp-probe");
        let start = std::time::Instant::now();
        loop {
            fs::write(&probe, []).unwrap();
            let metadata = fs::metadata(&probe).unwrap();
            if (metadata.ctime(), metadata.ctime_nsec()) > (original.ctime(), original.ctime_nsec())
            {
                fs::remove_file(probe).unwrap();
                return;
            }
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "filesystem timestamp did not advance"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    fn open(&self) -> File {
        File::open(self.0.join("base")).unwrap()
    }
    fn index(&self) -> std::path::PathBuf {
        self.0.join("index")
    }
    fn verify(&self) -> VerifiedBase {
        verify_at(self.open(), Some(&self.index()), settled_time(), |_| true).unwrap()
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}
fn settled_time() -> SystemTime {
    SystemTime::now() + Duration::from_secs(10)
}
fn passes() -> usize {
    HASH_PASSES.with(|n| n.get())
}

#[test]
fn cache_hit_skips_full_hash_and_keeps_read_guards() {
    let temp = Temp::new();
    if temp.cache_key().is_none() {
        return;
    }
    let before = passes();
    let first = temp.verify();
    assert_eq!(passes(), before + 1);
    let second = temp.verify();
    assert_eq!(passes(), before + 1);
    assert_eq!(first.identity(), second.identity());
    assert_eq!(second.read_sector(0).unwrap(), [1; 512]);
    temp.wait_for_timestamp_tick(&temp.open().metadata().unwrap());
    temp.set_mode(0o644);
    fs::write(temp.0.join("base"), [2; 512]).unwrap();
    assert!(second.read_sector(0).is_err());
}

#[test]
fn restored_mtime_still_misses_on_changed_ctime() {
    let temp = Temp::new();
    let Some(original_key) = temp.cache_key() else {
        return;
    };
    let original = temp.open().metadata().unwrap();
    let first = temp.verify();
    let before = passes();
    temp.wait_for_timestamp_tick(&original);
    temp.set_mode(0o644);
    fs::write(temp.0.join("base"), [2; 512]).unwrap();
    OpenOptions::new()
        .write(true)
        .open(temp.0.join("base"))
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(original.modified().unwrap()))
        .unwrap();
    temp.set_mode(0o444);
    let after = temp.open().metadata().unwrap();
    let Some(changed_key) = Key::from_metadata(&after) else {
        let second = temp.verify();
        assert_eq!(passes(), before + 1);
        assert_ne!(first.identity().base_digest, second.identity().base_digest);
        return;
    };
    assert_eq!(original_key.0[..5], changed_key.0[..5]);
    assert_ne!(original_key.0[5..], changed_key.0[5..]);
    let second = temp.verify();
    assert_eq!(passes(), before + 1);
    assert_ne!(first.identity().base_digest, second.identity().base_digest);
    assert_eq!(
        second.identity().base_digest,
        <[u8; 32]>::from(Sha256::digest([2; 512]))
    );
}

#[test]
fn recent_future_and_coarse_timestamps_are_never_cached() {
    let temp = Temp::new();
    let before = passes();
    for _ in 0..2 {
        verify_at(temp.open(), Some(&temp.index()), SystemTime::now(), |_| {
            true
        })
        .unwrap();
    }
    assert_eq!(passes(), before + 2);
    assert!(!temp.index().exists());
    let mut key = Key([1, 1, 512, 10, 1, 10, 1]);
    assert!(!key.settled_at(UNIX_EPOCH));
    let time = UNIX_EPOCH + Duration::new(key.0[5], key.0[6] as u32);
    assert!(!key.settled_at(time + Duration::from_secs(2)));
    key.0[4] = 0;
    assert!(!key.strong());
    key.0[4] = 1;
    key.0[1] = 0;
    assert!(!key.strong());
}

#[test]
fn disabled_and_remote_filesystems_hash_even_with_a_matching_entry() {
    let temp = Temp::new();
    if temp.cache_key().is_none() {
        return;
    }
    temp.verify();
    let before = passes();
    verify_at(temp.open(), Some(&temp.index()), settled_time(), |_| false).unwrap();
    verify_at(temp.open(), None, settled_time(), |_| true).unwrap();
    assert_eq!(passes(), before + 2);
    fs::remove_file(temp.index()).unwrap();
    verify_at(temp.open(), Some(&temp.index()), settled_time(), |_| false).unwrap();
    assert!(!temp.index().exists());
}

#[test]
fn classifiers_exclude_remote_userspace_memory_and_unknown_filesystems() {
    for name in [
        b"smbfs".as_slice(),
        b"nfs",
        b"afpfs",
        b"webdav",
        b"fuse",
        b"osxfuse",
        b"macfuse",
        b"tmpfs",
        b"ramfs",
        b"mfs",
        b"unknown",
    ] {
        assert!(!macos_local(name));
    }
    for name in [b"apfs".as_slice(), b"hfs", b"ufs"] {
        assert!(macos_local(name));
    }
    // NFS, SMB, CIFS, SMB2, FUSE, 9P, AFS, Ceph, tmpfs, ramfs and an unknown type.
    for kind in [
        0x6969, 0x517b, 0xff534d42, 0xfe534d42, 0x65735546, 0x01021997, 0x5346414f, 0x00c36400,
        0x01021994, 0x858458f6, 0,
    ] {
        assert!(!linux_local(kind));
    }
    for kind in [0xef53, 0x58465342, 0x9123683e, 0x2fc12fc1, 0xf2f52010] {
        assert!(linux_local(kind));
    }
}

#[test]
fn corrupt_truncated_oversized_and_unknown_indexes_are_rebuilt() {
    let temp = Temp::new();
    if temp.cache_key().is_none() {
        return;
    }
    temp.verify();
    let valid = fs::read(temp.index()).unwrap();
    let mut flipped = valid.clone();
    flipped[MAGIC.len() + 70] ^= 1;
    for invalid in [
        b"corrupt".to_vec(),
        valid[..valid.len() - 1].to_vec(),
        flipped,
        vec![0; MAX_BYTES + 1],
        b"unemupc-base-index 99\n".to_vec(),
    ] {
        fs::write(temp.index(), invalid).unwrap();
        let before = passes();
        temp.verify();
        assert_eq!(passes(), before + 1);
        assert_eq!(load(&temp.index()).unwrap().len(), 1);
    }
    assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 2);
}

#[test]
fn oldest_verified_entries_are_evicted_and_unwritable_cache_is_nonfatal() {
    let temp = Temp::new();
    let Some(key) = temp.cache_key() else {
        return;
    };
    let mut entries = Vec::new();
    for i in 0..MAX_ENTRIES {
        let mut old = key.clone();
        old.0[1] = u64::MAX - i as u64;
        entries.push(Entry {
            key: old,
            hashed_at: settled_time() - Duration::from_secs(3),
            digest: [0; 32],
        });
    }
    save(&temp.index(), &entries).unwrap();
    temp.verify();
    let entries = load(&temp.index()).unwrap();
    assert_eq!(entries.len(), MAX_ENTRIES);
    assert!(!entries.iter().any(|e| e.key.0[1] == u64::MAX));
    assert!(entries.iter().any(|e| e.key == key));
    assert!(fs::metadata(temp.index()).unwrap().len() <= MAX_BYTES as u64);
    verify_at(temp.open(), Some(&temp.0), settled_time(), |_| true).unwrap();
    assert!(temp.0.is_dir());
}

#[test]
fn cache_path_aliasing_the_base_never_replaces_immutable_bytes() {
    let temp = Temp::new();
    let path = temp.0.join("base");
    let before = passes();
    verify_at(temp.open(), Some(&path), settled_time(), |_| true).unwrap();
    assert_eq!(passes(), before + 1);
    assert_eq!(fs::read(&path).unwrap(), [1; 512]);
    let link = temp.0.join("base-link");
    fs::hard_link(&path, &link).unwrap();
    verify_at(temp.open(), Some(&link), settled_time(), |_| true).unwrap();
    assert_eq!(fs::read(link).unwrap(), [1; 512]);
    assert_eq!(fs::read(path).unwrap(), [1; 512]);
}

#[test]
fn writable_bases_are_never_cached_even_with_a_matching_entry() {
    for mode in [0o644, 0o464, 0o446] {
        let temp = Temp::new();
        temp.set_mode(mode);
        let before = passes();
        temp.verify();
        temp.verify();
        assert_eq!(passes(), before + 2);
        assert!(!temp.index().exists());
        if let Some(key) = Key::from_metadata(&temp.open().metadata().unwrap()) {
            save(
                &temp.index(),
                &[Entry {
                    key,
                    hashed_at: settled_time(),
                    digest: [9; 32],
                }],
            )
            .unwrap();
            let base = temp.verify();
            assert_eq!(passes(), before + 3);
            assert_eq!(
                base.identity().base_digest,
                <[u8; 32]>::from(Sha256::digest([1; 512]))
            );
        }
    }
}

#[test]
fn making_a_cached_base_writable_and_readonly_again_forces_rehash() {
    let temp = Temp::new();
    if temp.cache_key().is_none() {
        return;
    }
    let first = temp.verify();
    let index = fs::read(temp.index()).unwrap();
    temp.wait_for_timestamp_tick(&temp.open().metadata().unwrap());
    temp.set_mode(0o644);
    let before = passes();
    let writable = temp.verify();
    assert_eq!(passes(), before + 1);
    assert_eq!(fs::read(temp.index()).unwrap(), index);
    assert_eq!(first.identity(), writable.identity());
    temp.set_mode(0o444);
    let readonly = temp.verify();
    assert_eq!(passes(), before + 2);
    assert_eq!(readonly.identity(), writable.identity());
    let before = passes();
    temp.verify();
    let coarse = Key::from_metadata(&temp.open().metadata().unwrap()).is_none();
    assert_eq!(passes(), before + usize::from(coarse));
}
