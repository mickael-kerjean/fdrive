use super::*;

fn table() -> InodeTable {
    InodeTable {
        paths: HashMap::from([(ROOT, RelPath::root())]),
        inos: HashMap::from([(RelPath::root(), ROOT)]),
        lookups: HashMap::new(),
        next_ino: 2,
    }
}

#[test]
fn a_path_keeps_its_inode_after_the_kernel_forgets_every_lookup() {
    // Regression: KDE's KDirWatch reported the open folder as deleted after each copy,
    // because the kernel dropped its dentry and the re-lookup got a new inode number.
    let mut t = table();
    let path = RelPath::new("Private");
    let ino = t.ino(&path);
    t.bump(ino);
    t.bump(ino);

    t.forget(ino, 2);
    assert!(!t.lookups.contains_key(&ino), "kernel references are gone");
    assert_eq!(t.paths.get(&ino), Some(&path), "number still resolves to the path");
    assert_eq!(t.ino(&path), ino, "re-lookup returns the same number");
}

#[test]
fn a_released_path_gets_a_fresh_inode_once_the_old_one_is_forgotten() {
    let mut t = table();
    let path = RelPath::new("a/report.txt");
    let ino = t.ino(&path);
    t.bump(ino);

    t.release(&path); // deleted while the kernel still holds the inode
    assert_eq!(t.paths.get(&ino), Some(&path), "still referenced: ops on it must resolve");
    let fresh = t.ino(&path); // recreated under the same name
    assert_ne!(fresh, ino, "a new file never reuses the deleted file's number");

    t.forget(ino, 1);
    assert!(!t.paths.contains_key(&ino), "released number dropped after the last forget");
    assert_eq!(t.paths.get(&fresh), Some(&path));
    assert_eq!(t.ino(&path), fresh);
}

#[test]
fn releasing_a_directory_releases_everything_below_it() {
    let mut t = table();
    let dir = RelPath::new("Bak");
    let child = RelPath::new("Bak/old.txt");
    let sibling = RelPath::new("Backup");
    let (dir_ino, child_ino, sibling_ino) = (t.ino(&dir), t.ino(&child), t.ino(&sibling));

    t.release(&dir); // never looked up (readdir only): freed immediately
    assert!(!t.paths.contains_key(&dir_ino) && !t.paths.contains_key(&child_ino));
    assert!(!t.inos.contains_key(&dir) && !t.inos.contains_key(&child));
    assert_eq!(t.paths.get(&sibling_ino), Some(&sibling), "name prefix is not a descendant");
}

#[test]
fn forgetting_an_unlooked_or_root_inode_is_a_noop() {
    let mut t = table();
    let ino = t.ino(&RelPath::new("listed-only")); // readdir-style, never bumped
    t.forget(ino, 1);
    assert!(t.paths.contains_key(&ino), "no lookup count, nothing to forget");
    t.bump(ROOT);
    t.forget(ROOT, 1);
    assert_eq!(t.paths.get(&ROOT), Some(&RelPath::root()), "root is never freed");
}
