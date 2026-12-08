//! lingfs: a git-style, content-addressed object store as LingOS's root filesystem.

pub mod commit;
pub mod objects;
pub mod path;
pub mod tree;

pub use commit::{
    commit, commit_count, commit_root_at, load_commits, load_superblock, next_seq, root,
    save_commits, save_superblock, CommitEntry, COMMITS, MAGIC,
};
pub use objects::{
    find, get_object, load_index, object_len, put_object, save_dirty_index, save_index, Hash,
    IndexEntry, BLOCK_SIZE, DATA_REGION_START, EMPTY_ENTRY, INDEX_BLOCKS,
    INDEX_ENTRY_BYTES, LINGFS_BASE_LBA, MAX_COMMITS, MAX_OBJECTS, OBJECTS,
    SECTORS_PER_BLOCK, ZERO_HASH,
};
pub use path::{cwd, lookup_dir, resolve, set_cwd, split_path, CWD_LEN, RESOLVE_BUF};
pub use tree::{
    current_user, get_tree, make_meta, name_eq, print_ls_entry, print_mode, put_tree,
    set_current_user, str_to_name_buf, Kind, Meta, TreeEntries, EMPTY_META, EMPTY_TREE_ENTRY,
    MAX_TREE_ENTRIES, MODE_DIR_DEFAULT, MODE_FILE_DEFAULT, OWNER_LEN, TREE_ENTRY_BYTES,
    TREE_ENTRY_NAME_LEN,
};

/// Whether a volume is mounted (x86: the disk; the Pi: the SD card).
pub fn is_mounted() -> bool {
    unsafe { commit::COMMITS.mounted }
}

/// Format a fresh volume at sector `base` (the user asked for it explicitly).
pub fn format_region(base: u32) -> Result<(), ()> {
    objects::set_base_lba(base);
    format()
}

/// Mount the volume starting at sector `base` -- the Pi's SD card, where the
/// region after the partitions is formatted only if it is blank (all zero or
/// all 0xFF), never over data of unknown origin. Ok(true) = freshly formatted.
pub fn mount_region(base: u32) -> Result<bool, ()> {
    objects::set_base_lba(base);
    if commit::select_slot() && load_superblock().is_ok() {
        mount()?;
        return Ok(false);
    }
    objects::use_slot(base);
    let mut block = [0u8; BLOCK_SIZE];
    objects::read_block(base, &mut block)?;
    let blank = block.iter().all(|&b| b == 0) || block.iter().all(|&b| b == 0xFF);
    if !blank {
        return Err(());
    }
    format()?;
    Ok(true)
}

pub fn format() -> Result<(), ()> {
    objects::use_slot(objects::home_lba());
    commit::forget_other_slot();
    unsafe {
        commit::COMMITS.generation = 0;
        objects::OBJECTS.object_count = 0;
        objects::OBJECTS.next_free_block = 0;
        objects::OBJECTS.index = [EMPTY_ENTRY; MAX_OBJECTS];
        objects::OBJECTS.hash_slots = [0; MAX_OBJECTS];
        objects::OBJECTS.dirty_blocks = [false; INDEX_BLOCKS];

        commit::COMMITS.commit_count = 0;
        commit::COMMITS.next_seq = 0;
        commit::COMMITS.commits = [commit::EMPTY_COMMIT; MAX_COMMITS];
        commit::COMMITS.mounted = true;
    }
    save_superblock()?;
    save_index()?;
    save_commits()?;
    Ok(())
}

pub fn mount() -> Result<(), ()> {
    commit::select_slot();
    match load_superblock() {
        Ok((object_count, next_free_block, commit_count, next_seq)) => {
            unsafe {
                objects::OBJECTS.object_count = object_count;
                objects::OBJECTS.next_free_block = next_free_block;
                commit::COMMITS.commit_count = commit_count;
                commit::COMMITS.next_seq = next_seq;
            }
            load_index()?;
            load_commits()?;
            unsafe { commit::COMMITS.mounted = true };
            Ok(())
        },
        Err(()) => format(),
    }
}

/// Rewrite the volume into its other slot keeping only what `new_root` uses,
/// with `new_root` as the one commit. Ok(true) = done (the caller's commit is
/// made); Ok(false) = not worth it / not possible now, nothing changed.
/// `must` = the commit log is full, so compact even for little gain.
pub fn compact(new_root: Hash, must: bool) -> Result<bool, ()> {
    if unsafe { WRITERS_OPEN } > 0 {
        return Ok(false); // a streamed file's objects aren't linked yet
    }
    let Some(live) = live_objects(new_root) else {
        crate::console_write(b"lingfs: compaction skipped -- an object is missing
");
        return Ok(false);
    };
    let total = unsafe { objects::OBJECTS.object_count } as usize;
    if live.len() + commit::COMPACT_FREE_OBJECTS / 2 > MAX_OBJECTS {
        return Ok(false); // the live data itself fills the volume
    }
    if !must && total.saturating_sub(live.len()) < 256 {
        return Ok(false);
    }
    // Everything live into RAM first (at most MAX_OBJECTS x 4 KiB).
    let mut data: alloc::vec::Vec<(Hash, alloc::vec::Vec<u8>)> = alloc::vec::Vec::with_capacity(live.len());
    for h in &live {
        let mut block = [0u8; BLOCK_SIZE];
        let Ok(Some(n)) = get_object(h, &mut block) else { return Ok(false) };
        data.push((*h, block[..n].to_vec()));
    }
    let old = objects::base_lba();
    let target = objects::other_slot_lba();
    let gen = unsafe { commit::COMMITS.generation };
    objects::use_slot(target);
    objects::clear_table();
    let written = (|| -> Result<(), ()> {
        for (h, d) in &data {
            if objects::put_object_nosync(d)? != *h {
                return Err(());
            }
        }
        save_index()?;
        commit::restart_log(new_root);
        save_commits()?;
        unsafe { commit::COMMITS.generation = gen.wrapping_add(1) };
        save_superblock() // last: until here the old slot is the current one
    })();
    if written.is_err() {
        crate::console_write(b"lingfs: compaction failed -- staying on the old slot
");
        objects::use_slot(old);
        let (oc, nfb, cc, ns) = load_superblock()?;
        unsafe {
            objects::OBJECTS.object_count = oc;
            objects::OBJECTS.next_free_block = nfb;
            commit::COMMITS.commit_count = cc;
            commit::COMMITS.next_seq = ns;
        }
        objects::clear_table();
        unsafe {
            objects::OBJECTS.object_count = oc;
            objects::OBJECTS.next_free_block = nfb;
        }
        load_index()?;
        load_commits()?;
        return Ok(false);
    }
    let mut msg = alloc::string::String::from("lingfs: compacted ");
    msg.push_str(&alloc::format!("{} objects to {} ({} commits)
", total, live.len(), MAX_COMMITS));
    crate::console_write(msg.as_bytes());
    Ok(true)
}

/// Every object reachable from `root`: trees, file blobs, and the LBIG/LBG2
/// manifests and data blocks of big files. None if one is missing.
fn live_objects(root: Hash) -> Option<alloc::vec::Vec<Hash>> {
    #[derive(Clone, Copy)]
    enum Node {
        Tree,
        File,
        Leaf,
        Data,
    }
    let mut seen = alloc::collections::BTreeSet::new();
    let mut out = alloc::vec::Vec::new();
    if root == ZERO_HASH {
        return Some(out);
    }
    let mut stack = alloc::vec![(root, Node::Tree)];
    while let Some((h, node)) = stack.pop() {
        if h == ZERO_HASH || !seen.insert(h) {
            continue;
        }
        out.push(h);
        match node {
            Node::Data => {
                find(&h)?;
            },
            Node::Tree => {
                let mut entries: TreeEntries = [EMPTY_TREE_ENTRY; MAX_TREE_ENTRIES];
                let n = get_tree(&h, &mut entries).ok()??;
                for e in &entries[..n] {
                    stack.push((e.1, if e.2 == Kind::Tree { Node::Tree } else { Node::File }));
                }
            },
            Node::File | Node::Leaf => {
                let mut block = [0u8; BLOCK_SIZE];
                let len = get_object(&h, &mut block).ok()??;
                let magic = block.get(..4);
                // a file blob: LBIG lists data blocks, LBG2 lists LBIG leaves;
                // a leaf (under LBG2) always lists data blocks
                let child = match node {
                    Node::Leaf => Some(Node::Data),
                    _ if magic == Some(&BIG_MAGIC[..]) => Some(Node::Data),
                    _ if magic == Some(&BIG2_MAGIC[..]) => Some(Node::Leaf),
                    _ => None,
                };
                if let Some(kind) = child {
                    if len >= BIG_HEADER {
                        for i in 0..(len - BIG_HEADER) / 32 {
                            let mut c = ZERO_HASH;
                            c.copy_from_slice(&block[BIG_HEADER + i * 32..BIG_HEADER + (i + 1) * 32]);
                            stack.push((c, kind));
                        }
                    }
                }
            },
        }
    }
    Some(out)
}

/// Streamed writers whose objects aren't linked into the root yet (compaction
/// would drop them).
static mut WRITERS_OPEN: u32 = 0;

// Serializes root-modifying writes across cooperative tasks. Each commit is a
// read-root -> modify -> commit sequence, and the ATA writes inside it yield --
// so without this, two tasks could both read the same root, both commit on top
// of it, and the later one would silently drop the earlier's change (e.g. the
// Messenger task's roster write vanishing under the desktop's writes). The
// guard is re-entrant per task and yields until free, exactly like the net
// lock.
static mut FS_OWNER: i64 = -1;
static mut FS_DEPTH: u32 = 0;

/// A killed green thread held the FS lock: let it go (see netstack::forget_task).
pub fn forget_task(key: i64) -> bool {
    unsafe {
        if FS_OWNER == key {
            FS_OWNER = -1;
            FS_DEPTH = 0;
            return true;
        }
    }
    false
}

pub struct FsGuard;
impl FsGuard {
    pub fn new() -> Self {
        // Coroutine-aware identity (coro::task_key): a green thread's commit
        // and main's must not alias into one re-entrant owner. The spin gives
        // green threads a turn too -- the holder may be one.
        let me = crate::coro::task_key();
        unsafe {
            while FS_OWNER != -1 && FS_OWNER != me {
                crate::proc::sched::yield_now();
                crate::coro::yield_now();
            }
            FS_OWNER = me;
            FS_DEPTH += 1;
        }
        FsGuard
    }
}
impl Drop for FsGuard {
    fn drop(&mut self) {
        unsafe {
            if FS_DEPTH > 0 {
                FS_DEPTH -= 1;
            }
            if FS_DEPTH == 0 {
                FS_OWNER = -1;
            }
        }
    }
}

pub fn upsert_root_entry(name: &str, hash: Hash, kind: Kind, default_meta: Meta) -> Result<(), ()> {
    let _g = FsGuard::new();
    let mut entries: TreeEntries = [EMPTY_TREE_ENTRY; MAX_TREE_ENTRIES];
    let mut count = 0usize;
    let current_root = root();
    if current_root != ZERO_HASH {
        if let Some(n) = get_tree(&current_root, &mut entries)? {
            count = n;
        }
    }

    let mut replaced = false;
    for i in 0..count {
        if name_eq(&entries[i].0, name) {
            entries[i].1 = hash;
            entries[i].2 = kind;
            entries[i].3.modified_seq = next_seq();
            replaced = true;
            break;
        }
    }
    if !replaced {
        if count >= MAX_TREE_ENTRIES {
            return Err(());
        }
        entries[count] = ((str_to_name_buf(name), name.len()), hash, kind, default_meta);
        count += 1;
    }

    let refs: [(&str, Hash, Kind, Meta); MAX_TREE_ENTRIES] = {
        let mut r = [("", ZERO_HASH, Kind::Blob, EMPTY_META); MAX_TREE_ENTRIES];
        for i in 0..count {
            let (buf, len) = &entries[i].0;
            r[i] = (
                core::str::from_utf8(&buf[..*len]).unwrap_or(""),
                entries[i].1,
                entries[i].2,
                entries[i].3,
            );
        }
        r
    };
    let new_root = put_tree(&refs[..count])?;
    commit(new_root)
}

pub fn write_file(name: &str, content: &[u8]) -> Result<(), ()> {
    // Hold the FS lock across the WHOLE write (object store + root commit), not
    // just the commit -- otherwise the object-allocation step (next_free_block)
    // races another task and two writes clobber each other's blocks/root.
    let _g = FsGuard::new();
    let mut rbuf = [0u8; RESOLVE_BUF];
    let name = resolve(name, &mut rbuf);
    if let Some((dirname, fname)) = split_path(name) {
        return write_in_dir(dirname, fname, content);
    }
    let blob_hash = put_object(content)?;
    upsert_root_entry(name, blob_hash, Kind::Blob, make_meta(MODE_FILE_DEFAULT, next_seq()))
}

// -- Multi-block ("big") files -----------------------------------------------
// The single-block cap (4KiB) made wallpapers, real WAVs, and any package
// past toy size impossible. Big files are content-addressed like
// everything else: the data is chunked into ordinary blob objects and a
// MANIFEST blob lists their hashes -- "LBIG" (leaf: total_len u32 + up to
// 127 hashes = ~508KiB) with one level of indirection, "LBG2" (its
// entries are hashes of LBIG leaves), lifting the cap to ~64MiB. Root
// directory entries stay Kind::Blob; readers distinguish by the magic.
// The one disclosed collision hazard: a small file legitimately BEGINNING
// with the magic bytes would misread through `read_file_all` -- so
// `write_file_any` wraps such content in a manifest even when it fits a
// block, making the magic unambiguous on disk.

const BIG_MAGIC: &[u8; 4] = b"LBIG";
const BIG2_MAGIC: &[u8; 4] = b"LBG2";
const BIG_HEADER: usize = 8; // magic + total_len u32
const HASHES_PER_MANIFEST: usize = (BLOCK_SIZE - BIG_HEADER) / 32; // 127

fn build_leaf_manifest(chunk: &[u8]) -> Result<Hash, ()> {
    // `chunk` here is a run of data up to 127 blocks; store its blocks and
    // one LBIG manifest describing them.
    let mut manifest = [0u8; BLOCK_SIZE];
    manifest[..4].copy_from_slice(BIG_MAGIC);
    manifest[4..8].copy_from_slice(&(chunk.len() as u32).to_le_bytes());
    let mut n = 0usize;
    let mut off = 0usize;
    while off < chunk.len() {
        let take = (chunk.len() - off).min(BLOCK_SIZE);
        let h = put_object(&chunk[off..off + take])?;
        manifest[BIG_HEADER + n * 32..BIG_HEADER + (n + 1) * 32].copy_from_slice(&h);
        n += 1;
        off += take;
    }
    put_object(&manifest[..BIG_HEADER + n * 32])
}

/// Store `content` as an object and return the hash of its root -- a plain
/// blob for small content, or an LBIG/LBG2 manifest chain for anything
/// over one block (up to ~64MiB). Shared by the root and dir writers so a
/// big file works the same wherever it lives. `read_file_all` transparently
/// follows the manifest when it sees the magic.
fn store_content_hash(content: &[u8]) -> Result<Hash, ()> {
    let needs_manifest = content.len() > BLOCK_SIZE
        || content.get(..4) == Some(&BIG_MAGIC[..])
        || content.get(..4) == Some(&BIG2_MAGIC[..]);
    if !needs_manifest {
        return put_object(content);
    }
    let leaf_span = HASHES_PER_MANIFEST * BLOCK_SIZE;
    if content.len() <= leaf_span {
        build_leaf_manifest(content)
    } else {
        if content.len() > leaf_span * HASHES_PER_MANIFEST {
            return Err(()); // ~64MiB two-level cap, stated not hidden
        }
        let mut m2 = [0u8; BLOCK_SIZE];
        m2[..4].copy_from_slice(BIG2_MAGIC);
        m2[4..8].copy_from_slice(&(content.len() as u32).to_le_bytes());
        let mut n = 0usize;
        let mut off = 0usize;
        while off < content.len() {
            let take = (content.len() - off).min(leaf_span);
            let h = build_leaf_manifest(&content[off..off + take])?;
            m2[BIG_HEADER + n * 32..BIG_HEADER + (n + 1) * 32].copy_from_slice(&h);
            n += 1;
            off += take;
        }
        put_object(&m2[..BIG_HEADER + n * 32])
    }
}

/// Write a root file of any size (up to ~64MiB): small content is a plain
/// blob, larger content is chunked behind manifests. For a one-level
/// dir/file path use `write_in_dir_any`.
pub fn write_file_any(name: &str, content: &[u8]) -> Result<(), ()> {
    let _g = FsGuard::new(); // whole write atomic (object store + commit)
    let mut rbuf = [0u8; RESOLVE_BUF];
    let name = resolve(name, &mut rbuf);
    if let Some((dirname, fname)) = split_path(name) {
        return write_in_dir_any(dirname, fname, content);
    }
    let root_hash = store_content_hash(content)?;
    upsert_root_entry(name, root_hash, Kind::Blob, make_meta(MODE_FILE_DEFAULT, next_seq()))
}

/// Write a file of any size into a one-level directory (`dir/file`). The
/// dir entry points at the content's manifest (or plain blob), so
/// `read_file_all("dir/file")` transparently reassembles it. One level
/// only, matching lingfs's directory model.
pub fn write_in_dir_any(dirname: &str, fname: &str, content: &[u8]) -> Result<(), ()> {
    let _g = FsGuard::new();
    let mut entries: TreeEntries = [EMPTY_TREE_ENTRY; MAX_TREE_ENTRIES];
    let mut count = match lookup_dir(dirname)? {
        Some((existing, n)) => {
            entries = existing;
            n
        },
        None => 0,
    };
    let hash = store_content_hash(content)?;
    // Replace an existing same-named entry, else append.
    let mut slot = None;
    for i in 0..count {
        if name_eq(&entries[i].0, fname) {
            slot = Some(i);
            break;
        }
    }
    let i = match slot {
        Some(i) => i,
        None => {
            if count >= MAX_TREE_ENTRIES {
                return Err(());
            }
            count += 1;
            count - 1
        },
    };
    entries[i].0 = (str_to_name_buf(fname), fname.len());
    entries[i].1 = hash;
    entries[i].2 = Kind::Blob;
    entries[i].3 = make_meta(MODE_FILE_DEFAULT, next_seq());
    let refs: [(&str, Hash, Kind, Meta); MAX_TREE_ENTRIES] = {
        let mut r = [("", ZERO_HASH, Kind::Blob, EMPTY_META); MAX_TREE_ENTRIES];
        for j in 0..count {
            let (buf, len) = &entries[j].0;
            r[j] = (
                core::str::from_utf8(&buf[..*len]).unwrap_or(""),
                entries[j].1,
                entries[j].2,
                entries[j].3,
            );
        }
        r
    };
    let subtree = put_tree(&refs[..count])?;
    upsert_root_entry(dirname, subtree, Kind::Tree, make_meta(MODE_DIR_DEFAULT, next_seq()))
}

fn read_leaf_manifest(manifest: &[u8], mlen: usize, out: &mut [u8], got: &mut usize) -> Result<(), ()> {
    let total = u32::from_le_bytes([manifest[4], manifest[5], manifest[6], manifest[7]]) as usize;
    let count = (mlen - BIG_HEADER) / 32;
    let mut remaining = total;
    for i in 0..count {
        let mut h: Hash = ZERO_HASH;
        h.copy_from_slice(&manifest[BIG_HEADER + i * 32..BIG_HEADER + (i + 1) * 32]);
        let mut block = [0u8; BLOCK_SIZE];
        let Ok(Some(blen)) = get_object(&h, &mut block) else { return Err(()) };
        let want = remaining.min(blen);
        let take = want.min(out.len().saturating_sub(*got));
        out[*got..*got + take].copy_from_slice(&block[..take]);
        *got += take;
        remaining -= want;
        if take < want {
            return Ok(()); // caller's buffer full -- truncated read, reported via return length
        }
    }
    Ok(())
}

/// Read a file of any size into `out`, following manifests when present.
/// Returns the number of bytes written to `out` (truncated if `out` is
/// smaller than the file), `Ok(None)` if the file doesn't exist.
pub fn read_file_all(name: &str, out: &mut [u8]) -> Result<Option<usize>, ()> {
    // the stall recorder names a slow read (a path walk is several disk reads)
    crate::hitch::timed(b"file read (lingfs)", || read_file_all_untimed(name, out))
}

fn read_file_all_untimed(name: &str, out: &mut [u8]) -> Result<Option<usize>, ()> {
    let mut root = [0u8; BLOCK_SIZE];
    let Some(rlen) = read_file(name, &mut root)? else {
        return Ok(None);
    };
    if rlen >= BIG_HEADER && &root[..4] == BIG_MAGIC {
        let mut got = 0usize;
        read_leaf_manifest(&root, rlen, out, &mut got)?;
        return Ok(Some(got));
    }
    if rlen >= BIG_HEADER && &root[..4] == BIG2_MAGIC {
        let mut got = 0usize;
        let count = (rlen - BIG_HEADER) / 32;
        for i in 0..count {
            let mut h: Hash = ZERO_HASH;
            h.copy_from_slice(&root[BIG_HEADER + i * 32..BIG_HEADER + (i + 1) * 32]);
            let mut leaf = [0u8; BLOCK_SIZE];
            let Ok(Some(llen)) = get_object(&h, &mut leaf) else { return Err(()) };
            if llen < BIG_HEADER || &leaf[..4] != BIG_MAGIC {
                return Err(());
            }
            read_leaf_manifest(&leaf, llen, out, &mut got)?;
            if got >= out.len() {
                break;
            }
        }
        return Ok(Some(got));
    }
    let take = rlen.min(out.len());
    out[..take].copy_from_slice(&root[..take]);
    Ok(Some(take))
}

/// Logical size of a file (manifest-aware): what `read_file_all` would
/// return given a large-enough buffer.
pub fn file_size(name: &str) -> Option<usize> {
    let mut root = [0u8; BLOCK_SIZE];
    let Ok(Some(rlen)) = read_file(name, &mut root) else { return None };
    if rlen >= BIG_HEADER && (&root[..4] == BIG_MAGIC || &root[..4] == BIG2_MAGIC) {
        return Some(u32::from_le_bytes([root[4], root[5], root[6], root[7]]) as usize);
    }
    Some(rlen)
}

pub fn write_dir(dirname: &str, files: &[(&str, &[u8])]) -> Result<(), ()> {
    if files.len() > MAX_TREE_ENTRIES {
        return Err(());
    }
    let mut refs: [(&str, Hash, Kind, Meta); MAX_TREE_ENTRIES] =
        [("", ZERO_HASH, Kind::Blob, EMPTY_META); MAX_TREE_ENTRIES];
    for (i, (fname, content)) in files.iter().enumerate() {
        let blob_hash = put_object(content)?;
        refs[i] = (fname, blob_hash, Kind::Blob, make_meta(MODE_FILE_DEFAULT, next_seq()));
    }
    let subtree_hash = put_tree(&refs[..files.len()])?;
    upsert_root_entry(dirname, subtree_hash, Kind::Tree, make_meta(MODE_DIR_DEFAULT, next_seq()))
}

pub fn write_in_dir(dirname: &str, fname: &str, content: &[u8]) -> Result<(), ()> {
    let _g = FsGuard::new();
    let mut entries: TreeEntries = [EMPTY_TREE_ENTRY; MAX_TREE_ENTRIES];
    let mut count = match lookup_dir(dirname)? {
        Some((existing, n)) => {
            entries = existing;
            n
        },
        None => 0,
    };

    let blob_hash = put_object(content)?;
    let mut replaced = false;
    for i in 0..count {
        if name_eq(&entries[i].0, fname) {
            entries[i].1 = blob_hash;
            entries[i].3.modified_seq = next_seq();
            replaced = true;
            break;
        }
    }
    if !replaced {
        if count >= MAX_TREE_ENTRIES {
            return Err(());
        }
        entries[count] = (
            (str_to_name_buf(fname), fname.len()),
            blob_hash,
            Kind::Blob,
            make_meta(MODE_FILE_DEFAULT, next_seq()),
        );
        count += 1;
    }

    let refs: [(&str, Hash, Kind, Meta); MAX_TREE_ENTRIES] = {
        let mut r = [("", ZERO_HASH, Kind::Blob, EMPTY_META); MAX_TREE_ENTRIES];
        for i in 0..count {
            let (buf, len) = &entries[i].0;
            r[i] = (
                core::str::from_utf8(&buf[..*len]).unwrap_or(""),
                entries[i].1,
                entries[i].2,
                entries[i].3,
            );
        }
        r
    };
    let subtree_hash = put_tree(&refs[..count])?;
    upsert_root_entry(dirname, subtree_hash, Kind::Tree, make_meta(MODE_DIR_DEFAULT, next_seq()))
}

pub fn read_file(name: &str, out: &mut [u8; BLOCK_SIZE]) -> Result<Option<usize>, ()> {
    let mut rbuf = [0u8; RESOLVE_BUF];
    let name = resolve(name, &mut rbuf);
    // Split at the LAST '/': `lookup_dir` walks nested folders, so this reads
    // files at any depth (home/<user>/Music/song.wav); one-level paths are unchanged.
    if let Some(slash) = name.rfind('/') {
        let (dirname, fname) = (&name[..slash], &name[slash + 1..]);
        let Some((entries, count)) = lookup_dir(dirname)? else {
            return Ok(None);
        };
        for i in 0..count {
            if name_eq(&entries[i].0, fname) {
                return get_object(&entries[i].1, out);
            }
        }
        return Ok(None);
    }

    let current_root = root();
    if current_root == ZERO_HASH {
        return Ok(None);
    }
    let mut entries: TreeEntries = [EMPTY_TREE_ENTRY; MAX_TREE_ENTRIES];
    let Some(count) = get_tree(&current_root, &mut entries)? else {
        return Ok(None);
    };
    for i in 0..count {
        if name_eq(&entries[i].0, name) {
            return get_object(&entries[i].1, out);
        }
    }
    Ok(None)
}

fn is_hidden(name_buf: &[u8; TREE_ENTRY_NAME_LEN], name_len: usize) -> bool {
    name_len > 0 && name_buf[0] == b'.'
}

pub fn print_ls(path: &str, show_all: bool, long: bool) {
    let mut rbuf = [0u8; RESOLVE_BUF];
    let effective: &str = if path.is_empty() {
        cwd()
    } else {
        resolve(path, &mut rbuf)
    };
    let (entries, count) = if !effective.is_empty() {
        match lookup_dir(effective) {
            Ok(Some((entries, count))) => (entries, count),
            _ => {
                crate::console_write(b"(empty)\n");
                return;
            },
        }
    } else {
        let current_root = root();
        if current_root == ZERO_HASH {
            crate::console_write(b"(empty)\n");
            return;
        }
        let mut entries: TreeEntries = [EMPTY_TREE_ENTRY; MAX_TREE_ENTRIES];
        match get_tree(&current_root, &mut entries) {
            Ok(Some(count)) => (entries, count),
            _ => {
                crate::console_write(b"(empty)\n");
                return;
            },
        }
    };

    let mut shown = 0usize;
    for i in 0..count {
        let ((name_buf, name_len), _, _, _) = &entries[i];
        if !show_all && is_hidden(name_buf, *name_len) {
            continue;
        }
        print_ls_entry(&entries[i], long);
        shown += 1;
    }
    if shown == 0 {
        crate::console_write(b"(empty)\n");
    }
}

/// Structured directory listing for graphical callers (the WM's file
/// manager): the same walk as `print_ls`, but handing back one entry per
/// call instead of printing -- index-driven so a caller with no allocator
/// and no closures (the WM's fixed-size row loop) can enumerate. Hidden
/// (dot-prefixed) entries are skipped, matching `ls` without `-a`.
/// Returns `(name_len_copied_into_name_out, is_dir)`, or `None` past the
/// end / on any filesystem error (a graphical list has no error channel
/// better than "shows empty" -- the shell's `ls` remains the diagnosing
/// tool).
pub fn list_entry(path: &str, index: usize, name_out: &mut [u8]) -> Option<(usize, bool)> {
    let mut rbuf = [0u8; RESOLVE_BUF];
    let effective: &str = if path.is_empty() { "" } else { resolve(path, &mut rbuf) };
    let (entries, count) = if !effective.is_empty() {
        match lookup_dir(effective) {
            Ok(Some((entries, count))) => (entries, count),
            _ => return None,
        }
    } else {
        let current_root = root();
        if current_root == ZERO_HASH {
            return None;
        }
        let mut entries: TreeEntries = [EMPTY_TREE_ENTRY; MAX_TREE_ENTRIES];
        match get_tree(&current_root, &mut entries) {
            Ok(Some(count)) => (entries, count),
            _ => return None,
        }
    };

    let mut visible = 0usize;
    for i in 0..count {
        let ((name_buf, name_len), _, kind, _) = &entries[i];
        if is_hidden(name_buf, *name_len) {
            continue;
        }
        if visible == index {
            let n = (*name_len).min(name_out.len());
            name_out[..n].copy_from_slice(&name_buf[..n]);
            return Some((n, matches!(kind, Kind::Tree)));
        }
        visible += 1;
    }
    None
}

const BUILTIN_COMMANDS: [&str; 9] =
    ["help", "clear", "ls", "cat", "write", "hostname", "about", "selftest", "theme"];

pub fn seed_defaults() -> Result<(), ()> {
    let driver = crate::fs::blockdev::active_driver_name();
    let desc: &[u8] = if driver == "ahci0" {
        b"AHCI (SATA) block device, detected via PCI enumeration\n"
    } else {
        b"ATA PIO block device (legacy IDE fallback)\n"
    };
    write_dir("dev", &[(driver, desc)])?;

    let mut bin_entries: [(&str, &[u8]); BUILTIN_COMMANDS.len()] =
        [("", b"" as &[u8]); BUILTIN_COMMANDS.len()];
    for (i, name) in BUILTIN_COMMANDS.iter().enumerate() {
        bin_entries[i] = (name, b"built-in shell command\n");
    }
    write_dir("bin", &bin_entries)?;
    Ok(())
}

pub fn self_test() -> bool {
    if mount().is_err() {
        return false;
    }

    let content = b"hello lingfs";
    let Ok(hash1) = put_object(content) else { return false };

    let mut out = [0u8; BLOCK_SIZE];
    let Ok(Some(len)) = get_object(&hash1, &mut out) else { return false };
    if &out[..len] != content {
        return false;
    }

    let count_before = unsafe { objects::OBJECTS.object_count };
    let Ok(hash2) = put_object(content) else { return false };
    if hash1 != hash2 || unsafe { objects::OBJECTS.object_count } != count_before {
        return false;
    }

    let Ok(tree_hash) = put_tree(&[("hello.txt", hash1, Kind::Blob, make_meta(MODE_FILE_DEFAULT, next_seq()))])
    else {
        return false;
    };
    if commit(tree_hash).is_err() {
        return false;
    }
    if root() != tree_hash {
        return false;
    }

    let mut entries: TreeEntries = [EMPTY_TREE_ENTRY; MAX_TREE_ENTRIES];
    let Ok(Some(n)) = get_tree(&tree_hash, &mut entries) else { return false };
    if n != 1 {
        return false;
    }
    let ((name, name_len), entry_hash, kind, _) = entries[0];
    &name[..name_len] == b"hello.txt" && entry_hash == hash1 && kind == Kind::Blob
}

// -- Nested paths ------------------------------------------------------------
// The writers above only reach one level (`dir/file`). Home folders need
// `home/<user>/Music/song.wav`, so these rebuild every tree along a path of
// any depth (each level re-hashed bottom-up, then one commit), the same
// content-addressed way the one-level writers do. Each tree still holds at
// most MAX_TREE_ENTRIES entries.

/// Upsert `leaf` (hash, kind, meta) at `segs` under the tree `tree`
/// (ZERO_HASH = empty), returning the new tree's hash. Intermediate
/// directories are created as needed; with `keep_dir`, an existing directory
/// at the leaf is kept as is (mkdir on an existing folder).
fn upsert_deep(tree: Hash, segs: &[&str], leaf: (Hash, Kind, Meta), keep_dir: bool) -> Result<Hash, ()> {
    let mut entries: TreeEntries = [EMPTY_TREE_ENTRY; MAX_TREE_ENTRIES];
    let mut count = 0usize;
    if tree != ZERO_HASH {
        if let Some(n) = get_tree(&tree, &mut entries)? {
            count = n;
        }
    }
    let name = segs[0];
    let at = (0..count).find(|&i| name_eq(&entries[i].0, name));
    let (hash, kind, meta) = if segs.len() == 1 {
        match at {
            Some(i) if keep_dir && matches!(entries[i].2, Kind::Tree) && matches!(leaf.1, Kind::Tree) => return Ok(tree),
            Some(i) => (leaf.0, leaf.1, Meta { modified_seq: next_seq(), ..entries[i].3 }),
            None => leaf,
        }
    } else {
        let child = match at {
            Some(i) if matches!(entries[i].2, Kind::Tree) => entries[i].1,
            Some(_) => return Err(()), // a file is in the way
            None => ZERO_HASH,
        };
        let sub = upsert_deep(child, &segs[1..], leaf, keep_dir)?;
        let meta = match at {
            Some(i) => Meta { modified_seq: next_seq(), ..entries[i].3 },
            None => make_meta(MODE_DIR_DEFAULT, next_seq()),
        };
        (sub, Kind::Tree, meta)
    };
    match at {
        Some(i) => {
            entries[i].1 = hash;
            entries[i].2 = kind;
            entries[i].3 = meta;
        },
        None => {
            if count >= MAX_TREE_ENTRIES {
                return Err(());
            }
            entries[count] = ((str_to_name_buf(name), name.len()), hash, kind, meta);
            count += 1;
        },
    }
    let mut refs = [("", ZERO_HASH, Kind::Blob, EMPTY_META); MAX_TREE_ENTRIES];
    for i in 0..count {
        let (buf, len) = &entries[i].0;
        refs[i] = (core::str::from_utf8(&buf[..*len]).unwrap_or(""), entries[i].1, entries[i].2, entries[i].3);
    }
    put_tree(&refs[..count])
}

/// The tree `tree` without `segs` (one name per level): `Ok(None)` when the
/// path is not there, else the hash of the rewritten tree. Content-addressed
/// like every other write: the parent trees up to the root are re-put, the
/// dropped entry's objects simply stop being referenced.
fn remove_deep(tree: Hash, segs: &[&str]) -> Result<Option<Hash>, ()> {
    if tree == ZERO_HASH {
        return Ok(None);
    }
    let mut entries: TreeEntries = [EMPTY_TREE_ENTRY; MAX_TREE_ENTRIES];
    let Some(count) = get_tree(&tree, &mut entries)? else { return Ok(None) };
    let name = segs[0];
    let Some(at) = (0..count).find(|&i| name_eq(&entries[i].0, name)) else { return Ok(None) };
    let drop_at = if segs.len() == 1 {
        true
    } else {
        if !matches!(entries[at].2, Kind::Tree) {
            return Ok(None);
        }
        match remove_deep(entries[at].1, &segs[1..])? {
            Some(sub) => {
                entries[at].1 = sub;
                entries[at].3.modified_seq = next_seq();
            },
            None => return Ok(None),
        }
        false
    };
    let mut refs = [("", ZERO_HASH, Kind::Blob, EMPTY_META); MAX_TREE_ENTRIES];
    let mut n = 0;
    for i in 0..count {
        if drop_at && i == at {
            continue;
        }
        let (buf, len) = &entries[i].0;
        refs[n] = (core::str::from_utf8(&buf[..*len]).unwrap_or(""), entries[i].1, entries[i].2, entries[i].3);
        n += 1;
    }
    Ok(Some(put_tree(&refs[..n])?))
}

/// Remove the file or folder (with everything in it) at `path`, absolute and
/// `/`-separated. `Ok(false)` when there is no such path.
pub fn remove_path(path: &str) -> Result<bool, ()> {
    let _g = FsGuard::new();
    let mut segs = [""; 16];
    let n = path_segments(path, &mut segs);
    if n == 0 {
        return Err(());
    }
    match remove_deep(root(), &segs[..n])? {
        Some(new_root) => {
            commit(new_root)?;
            Ok(true)
        },
        None => Ok(false),
    }
}

fn path_segments<'a>(path: &'a str, out: &mut [&'a str; 16]) -> usize {
    let mut n = 0;
    for s in path.split('/') {
        if !s.is_empty() && n < out.len() {
            out[n] = s;
            n += 1;
        }
    }
    n
}

fn commit_deep(path: &str, leaf: (Hash, Kind, Meta), keep_dir: bool) -> Result<(), ()> {
    let mut segs = [""; 16];
    let n = path_segments(path, &mut segs);
    if n == 0 {
        return Err(());
    }
    let new_root = upsert_deep(root(), &segs[..n], leaf, keep_dir)?;
    commit(new_root)
}

/// Create the folder `path` (and every missing parent), keeping any folder
/// that already exists and its contents. Absolute (from the root), `/`-separated.
pub fn mkdir_p(path: &str) -> Result<(), ()> {
    let _g = FsGuard::new();
    let empty = put_tree(&[])?;
    commit_deep(path, (empty, Kind::Tree, make_meta(MODE_DIR_DEFAULT, next_seq())), true)
}

/// Write a file of any size (~64MiB cap) at a path of any depth, creating
/// missing parent folders.
pub fn write_path_any(path: &str, content: &[u8]) -> Result<(), ()> {
    let _g = FsGuard::new();
    let h = store_content_hash(content)?;
    commit_deep(path, (h, Kind::Blob, make_meta(MODE_FILE_DEFAULT, next_seq())), false)
}

/// Link content stored with a [`ContentWriter`] in at `path` (any depth, missing parents
/// created) in one commit: the streamed counterpart of [`write_path_any`].
pub fn link_file(path: &str, content: Hash) -> Result<(), ()> {
    let _g = FsGuard::new();
    commit_deep(path, (content, Kind::Blob, make_meta(MODE_FILE_DEFAULT, next_seq())), false)
}

/// The content hash of the file or folder at `path` (changes with anything in it).
pub fn entry_hash(path: &str) -> Option<Hash> {
    entry_at(path).map(|e| e.0)
}

/// The tree entry at `path` (hash, kind, meta); None when missing or root.
fn entry_at(path: &str) -> Option<(Hash, Kind, Meta)> {
    let mut segs = [""; 16];
    let n = path_segments(path, &mut segs);
    if n == 0 {
        return None;
    }
    let mut tree = root();
    for (k, seg) in segs[..n].iter().enumerate() {
        if tree == ZERO_HASH {
            return None;
        }
        let mut entries: TreeEntries = [EMPTY_TREE_ENTRY; MAX_TREE_ENTRIES];
        let count = get_tree(&tree, &mut entries).ok()??;
        let i = (0..count).find(|&i| name_eq(&entries[i].0, seg))?;
        if k + 1 == n {
            return Some((entries[i].1, entries[i].2, entries[i].3));
        }
        if !matches!(entries[i].2, Kind::Tree) {
            return None;
        }
        tree = entries[i].1;
    }
    None
}

/// Move a file or a whole folder (hidden files included) from `from` to `to`
/// in ONE commit: the subtree is relinked by hash, nothing is copied, and a
/// crash leaves either the old or the new layout. Fails if `to` exists.
pub fn move_path(from: &str, to: &str) -> Result<(), ()> {
    let _g = FsGuard::new();
    let leaf = entry_at(from).ok_or(())?;
    if entry_at(to).is_some() {
        return Err(());
    }
    let mut segs_to = [""; 16];
    let nt = path_segments(to, &mut segs_to);
    let mut segs_from = [""; 16];
    let nf = path_segments(from, &mut segs_from);
    if nt == 0 || nf == 0 {
        return Err(());
    }
    let with_new = upsert_deep(root(), &segs_to[..nt], leaf, false)?;
    let new_root = remove_deep(with_new, &segs_from[..nf])?.ok_or(())?;
    commit(new_root)
}

/// Does `path` exist, and is it a folder? (None = missing.)
pub fn path_kind(path: &str) -> Option<bool> {
    let mut segs = [""; 16];
    let n = path_segments(path, &mut segs);
    if n == 0 {
        return Some(true);
    }
    let mut tree = root();
    for (k, seg) in segs[..n].iter().enumerate() {
        if tree == ZERO_HASH {
            return None;
        }
        let mut entries: TreeEntries = [EMPTY_TREE_ENTRY; MAX_TREE_ENTRIES];
        let count = get_tree(&tree, &mut entries).ok()??;
        let i = (0..count).find(|&i| name_eq(&entries[i].0, seg))?;
        let is_dir = matches!(entries[i].2, Kind::Tree);
        if k + 1 == n {
            return Some(is_dir);
        }
        if !is_dir {
            return None;
        }
        tree = entries[i].1;
    }
    None
}

// -- Streaming writers + capacity (lingfu's streaming package installer) ------
// A package download can be far bigger than any single heap allocation, so
// the installer stores each file block by block as it is decompressed
// (`ContentWriter`, producing exactly the plain-blob / LBIG / LBG2 layout
// `store_content_hash` writes) and links the finished files into one tree it
// commits once (`put_dir` + `link_root_dir`) -- atomic: an aborted or
// checksum-failed install never becomes visible. lingfs is append-only (no
// object is ever freed), so callers check `free_objects` BEFORE writing.

/// Object slots still unused on this volume (each holds one 4 KiB block).
pub fn free_objects() -> usize {
    MAX_OBJECTS.saturating_sub(unsafe { objects::OBJECTS.object_count } as usize)
}

/// Commits still available on this volume (every file write/commit uses one).
pub fn commits_left() -> usize {
    MAX_COMMITS.saturating_sub(commit_count() as usize)
}

/// Upper bound on the object slots a `len`-byte file takes (data blocks plus
/// its manifests), for capacity checks before writing.
pub fn objects_for(len: usize) -> usize {
    if len <= BLOCK_SIZE {
        return 2; // a plain blob (or a one-block manifest-wrapped one)
    }
    let blocks = len.div_ceil(BLOCK_SIZE);
    let leaves = blocks.div_ceil(HASHES_PER_MANIFEST);
    blocks + leaves + if leaves > 1 { 1 } else { 0 }
}

/// The largest file lingfs can hold (the two-level manifest ceiling).
pub const MAX_FILE_BYTES: usize = HASHES_PER_MANIFEST * BLOCK_SIZE * HASHES_PER_MANIFEST;

fn put_object_guarded(data: &[u8]) -> Result<Hash, ()> {
    let _g = FsGuard::new();
    put_object(data)
}

/// Store one file's content incrementally (no whole-file buffer). Feed it with
/// `write`, then `finish` returns the content hash to link into a tree.
pub struct ContentWriter {
    block: alloc::vec::Vec<u8>,
    leaf: alloc::vec::Vec<Hash>,
    leaf_bytes: usize,
    leaves: alloc::vec::Vec<Hash>,
    total: usize,
}

impl Default for ContentWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ContentWriter {
    fn drop(&mut self) {
        unsafe { WRITERS_OPEN = WRITERS_OPEN.saturating_sub(1) };
    }
}

impl ContentWriter {
    pub fn new() -> Self {
        unsafe { WRITERS_OPEN += 1 };
        ContentWriter {
            block: alloc::vec::Vec::with_capacity(BLOCK_SIZE),
            leaf: alloc::vec::Vec::new(),
            leaf_bytes: 0,
            leaves: alloc::vec::Vec::new(),
            total: 0,
        }
    }

    fn push_data(&mut self, data: &[u8]) -> Result<(), ()> {
        let h = put_object_guarded(data)?;
        self.leaf.push(h);
        self.leaf_bytes += data.len();
        if self.leaf.len() == HASHES_PER_MANIFEST {
            self.close_leaf()?;
        }
        Ok(())
    }

    fn close_leaf(&mut self) -> Result<(), ()> {
        if self.leaf.is_empty() {
            return Ok(());
        }
        if self.leaves.len() >= HASHES_PER_MANIFEST {
            return Err(()); // over the ~64MiB two-level cap
        }
        let mut manifest = [0u8; BLOCK_SIZE];
        manifest[..4].copy_from_slice(BIG_MAGIC);
        manifest[4..8].copy_from_slice(&(self.leaf_bytes as u32).to_le_bytes());
        for (i, h) in self.leaf.iter().enumerate() {
            manifest[BIG_HEADER + i * 32..BIG_HEADER + (i + 1) * 32].copy_from_slice(h);
        }
        let n = self.leaf.len();
        let h = put_object_guarded(&manifest[..BIG_HEADER + n * 32])?;
        self.leaves.push(h);
        self.leaf.clear();
        self.leaf_bytes = 0;
        Ok(())
    }

    /// A full block is ready in `self.block` and more data follows (flushing
    /// lazily keeps a file of at most one block unstored until `finish`, where
    /// it may become a plain blob).
    fn flush_block(&mut self) -> Result<(), ()> {
        let b = core::mem::replace(&mut self.block, alloc::vec::Vec::with_capacity(BLOCK_SIZE));
        self.push_data(&b)
    }

    pub fn write(&mut self, mut data: &[u8]) -> Result<(), ()> {
        while !data.is_empty() {
            if self.block.len() == BLOCK_SIZE {
                self.flush_block()?;
            }
            let take = (BLOCK_SIZE - self.block.len()).min(data.len());
            self.block.extend_from_slice(&data[..take]);
            self.total += take;
            data = &data[take..];
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<Hash, ()> {
        if self.total > MAX_FILE_BYTES {
            return Err(());
        }
        if self.total <= BLOCK_SIZE {
            // Small file: a plain blob unless it begins with a manifest magic
            // (then wrapped in a manifest, exactly like `store_content_hash`).
            let whole = core::mem::take(&mut self.block);
            let magic = whole.get(..4) == Some(&BIG_MAGIC[..]) || whole.get(..4) == Some(&BIG2_MAGIC[..]);
            if !magic {
                return put_object_guarded(&whole);
            }
            self.push_data(&whole)?;
        } else if !self.block.is_empty() {
            let b = core::mem::take(&mut self.block);
            self.push_data(&b)?;
        }
        if self.leaves.is_empty() {
            // One leaf covers the whole file: it IS the root manifest.
            let mut manifest = [0u8; BLOCK_SIZE];
            manifest[..4].copy_from_slice(BIG_MAGIC);
            manifest[4..8].copy_from_slice(&(self.leaf_bytes as u32).to_le_bytes());
            for (i, h) in self.leaf.iter().enumerate() {
                manifest[BIG_HEADER + i * 32..BIG_HEADER + (i + 1) * 32].copy_from_slice(h);
            }
            return put_object_guarded(&manifest[..BIG_HEADER + self.leaf.len() * 32]);
        }
        self.close_leaf()?;
        if self.leaves.len() == 1 {
            // Exactly 127 blocks: the single leaf is the root manifest.
            return Ok(self.leaves[0]);
        }
        let mut m2 = [0u8; BLOCK_SIZE];
        m2[..4].copy_from_slice(BIG2_MAGIC);
        m2[4..8].copy_from_slice(&(self.total as u32).to_le_bytes());
        for (i, h) in self.leaves.iter().enumerate() {
            m2[BIG_HEADER + i * 32..BIG_HEADER + (i + 1) * 32].copy_from_slice(h);
        }
        put_object_guarded(&m2[..BIG_HEADER + self.leaves.len() * 32])
    }
}

/// Put one directory tree object from `(name, hash, is_dir)` entries (at most
/// `MAX_TREE_ENTRIES`). Returns the tree hash, for a parent tree or the root.
pub fn put_dir(entries: &[(&str, Hash, bool)]) -> Result<Hash, ()> {
    if entries.len() > MAX_TREE_ENTRIES {
        return Err(());
    }
    let _g = FsGuard::new();
    let mut refs = [("", ZERO_HASH, Kind::Blob, EMPTY_META); MAX_TREE_ENTRIES];
    for (i, (n, h, d)) in entries.iter().enumerate() {
        let mode = if *d { MODE_DIR_DEFAULT } else { MODE_FILE_DEFAULT };
        refs[i] = (*n, *h, if *d { Kind::Tree } else { Kind::Blob }, make_meta(mode, next_seq()));
    }
    put_tree(&refs[..entries.len()])
}

/// Link a finished tree into the root as folder `name` (replacing any folder
/// of that name) in ONE commit.
pub fn link_root_dir(name: &str, tree: Hash) -> Result<(), ()> {
    upsert_root_entry(name, tree, Kind::Tree, make_meta(MODE_DIR_DEFAULT, next_seq()))
}

/// Entries in the root folder (each package takes one; at most `MAX_TREE_ENTRIES`).
pub fn root_entry_count() -> usize {
    let r = root();
    if r == ZERO_HASH {
        return 0;
    }
    let mut entries: TreeEntries = [EMPTY_TREE_ENTRY; MAX_TREE_ENTRIES];
    get_tree(&r, &mut entries).ok().flatten().unwrap_or(0)
}

/// (objects reachable from the current root, objects stored): the Trash app's "analyze".
/// lingfs never frees an object until a compaction, so the difference is what one would reclaim.
/// None when the tree refers to an object that is missing (the check failed).
pub fn object_stats() -> Option<(usize, usize)> {
    if !is_mounted() {
        return None;
    }
    let live = live_objects(root())?;
    Some((live.len(), unsafe { objects::OBJECTS.object_count } as usize))
}

/// The disk tools' "optimize" for lingfs: the same compaction commits run when the volume fills
/// (everything live is rewritten into the other slot, the superblock last, so a failure leaves the
/// old slot current). Ok(true) = compacted, Ok(false) = too little to gain / not possible now.
pub fn compact_now() -> Result<bool, ()> {
    let _g = FsGuard::new();
    compact(root(), false)
}
