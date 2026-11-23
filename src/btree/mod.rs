//! B+tree storage for tables: rowid → row bytes, spread over many pages.
//!
//! # Shape
//!
//! ```text
//!                  root (interior)          ← page number never changes
//!                 /       |       \
//!          interior   interior   interior
//!          /   \       /   \       /   \
//!       leaf → leaf → leaf → leaf → leaf → leaf   (linked left to right)
//! ```
//!
//! Rows live only in [`leaf`] pages; [`interior`] pages hold keys that say
//! which child to follow. A tree starts as a single leaf, which is its root.
//! Each leaf points at its right sibling, so a full scan walks down to the
//! leftmost leaf once and then just follows those links.
//!
//! # Inserting and splitting
//!
//! An insert walks down to the leaf that should hold the rowid and adds the
//! row there. If the leaf is full it **splits**: its rows plus the new one
//! are divided between it and a newly allocated page to its right, and the
//! parent gets a new key separating the two. If that makes the parent
//! overflow, the parent splits the same way, and so on up the tree.
//!
//! When the **root** splits, its contents are copied to a new page, and the
//! root becomes an interior page over that copy and the new right half. The
//! tree grows one level taller, but the root keeps its page number, so the
//! catalog's pointer to it never has to change.
//!
//! Rowids are usually handed out in increasing order, so when the new row
//! is the largest in a leaf, the split leaves every existing row where it
//! is and moves only the new row to the new page. Leaves then fill up
//! completely instead of being left half empty.
//!
//! # Limits
//!
//! A row's encoded bytes may be at most [`MAX_PAYLOAD`] (about half a
//! page). That guarantees splitting a full leaf in two always works; bigger
//! rows would need overflow pages. Rows are never deleted, so pages are
//! never merged or freed.

mod bytes;
pub mod interior;
pub mod leaf;

use interior::{Interior, InteriorMut};
use leaf::{InsertError, Leaf, LeafMut};

use crate::pager::{PAGE_SIZE, Pager, Storage};

/// Largest row, in encoded bytes, that [`insert`] accepts.
///
/// A leaf has `PAGE_SIZE - 12` usable bytes and each row costs its payload
/// plus 12 (slot and cell header). Keeping every row within half of that
/// means any full leaf plus one more row can be split into two that fit.
pub const MAX_PAYLOAD: usize = (PAGE_SIZE - 12) / 2 - 12;

/// Make a new, empty tree and return its root page.
pub fn create<S: Storage>(pager: &mut Pager<S>) -> Result<usize, String> {
    let root = pager.num_pages();
    LeafMut::init(pager.page_mut(root).map_err(io_err)?);
    Ok(root)
}

/// Add a row. Errors if `rowid` is already in the tree or `payload` is
/// longer than [`MAX_PAYLOAD`].
pub fn insert<S: Storage>(
    pager: &mut Pager<S>,
    root: usize,
    rowid: i64,
    payload: &[u8],
) -> Result<(), String> {
    if payload.len() > MAX_PAYLOAD {
        return Err(format!(
            "row is {} bytes, the most allowed is {MAX_PAYLOAD}",
            payload.len()
        ));
    }
    let Some(split) = insert_into(pager, root, rowid, payload)? else {
        return Ok(());
    };

    // The root split: move its left half to a new page and make the root an
    // interior page over the two halves.
    let left_half = *pager.page(root).map_err(io_err)?;
    let left = pager.num_pages();
    *pager.page_mut(left).map_err(io_err)? = left_half;
    InteriorMut::init(pager.page_mut(root).map_err(io_err)?, split.right).push(left, split.key);
    Ok(())
}

/// Every row in rowid order.
pub fn scan<S: Storage>(pager: &mut Pager<S>, root: usize) -> Result<Vec<(i64, Vec<u8>)>, String> {
    // Down the leftmost edge to the first leaf...
    let mut page = root;
    while is_interior(pager, page)? {
        page = Interior::new(pager.page(page).map_err(io_err)?)?.child(0);
    }
    // ...then along the sibling links.
    let mut rows = Vec::new();
    loop {
        let leaf = Leaf::new(pager.page(page).map_err(io_err)?)?;
        rows.extend(
            leaf.iter()
                .map(|(rowid, payload)| (rowid, payload.to_vec())),
        );
        match leaf.next_leaf() {
            0 => return Ok(rows),
            next => page = next as usize,
        }
    }
}

/// The largest rowid in the tree, or `None` if it is empty.
pub fn last_rowid<S: Storage>(pager: &mut Pager<S>, root: usize) -> Result<Option<i64>, String> {
    let mut page = root;
    while is_interior(pager, page)? {
        let node = Interior::new(pager.page(page).map_err(io_err)?)?;
        page = node.child(node.key_count());
    }
    let leaf = Leaf::new(pager.page(page).map_err(io_err)?)?;
    Ok(leaf.cell_count().checked_sub(1).map(|i| leaf.rowid(i)))
}

/// A page that split in two: the original keeps rowids `<= key`, the new
/// page `right` holds the rest.
struct Split {
    key: i64,
    right: usize,
}

/// Insert into the subtree at `page`, returning the split if `page` had to
/// split to make room.
fn insert_into<S: Storage>(
    pager: &mut Pager<S>,
    page: usize,
    rowid: i64,
    payload: &[u8],
) -> Result<Option<Split>, String> {
    if !is_interior(pager, page)? {
        return insert_into_leaf(pager, page, rowid, payload);
    }

    let (index, child) = {
        let node = Interior::new(pager.page(page).map_err(io_err)?)?;
        let index = node.child_index(rowid);
        (index, node.child(index))
    };
    let Some(split) = insert_into(pager, child, rowid, payload)? else {
        return Ok(None);
    };

    let mut node = InteriorMut::new(pager.page_mut(page).map_err(io_err)?)?;
    if !node.as_ref().is_full() {
        node.insert_split(index, split.key, split.right);
        return Ok(None);
    }

    // This page is full too: lay out its children and keys with the new
    // split added, keep the left half here, move the right half to a new
    // page, and pass the middle key up to the parent.
    let node = node.as_ref();
    let n = node.key_count();
    let mut children: Vec<usize> = (0..=n).map(|i| node.child(i)).collect();
    let mut keys: Vec<i64> = (0..n).map(|i| node.key(i)).collect();
    keys.insert(index, split.key);
    children.insert(index + 1, split.right);

    let mid = keys.len() / 2;
    let mut left = InteriorMut::init(pager.page_mut(page).map_err(io_err)?, children[mid]);
    for i in 0..mid {
        left.push(children[i], keys[i]);
    }
    let right_page = pager.num_pages();
    let last = *children.last().unwrap();
    let mut right = InteriorMut::init(pager.page_mut(right_page).map_err(io_err)?, last);
    for i in mid + 1..keys.len() {
        right.push(children[i], keys[i]);
    }
    Ok(Some(Split {
        key: keys[mid],
        right: right_page,
    }))
}

fn insert_into_leaf<S: Storage>(
    pager: &mut Pager<S>,
    page: usize,
    rowid: i64,
    payload: &[u8],
) -> Result<Option<Split>, String> {
    let mut leaf = LeafMut::new(pager.page_mut(page).map_err(io_err)?)?;
    match leaf.insert(rowid, payload) {
        Ok(()) => return Ok(None),
        Err(InsertError::DuplicateKey) => return Err(format!("rowid {rowid} already exists")),
        Err(InsertError::Full) => {}
    }

    // Gather every row, including the new one, in rowid order.
    let leaf = leaf.as_ref();
    let next_leaf = leaf.next_leaf();
    let mut rows: Vec<(i64, &[u8])> = leaf.iter().collect();
    let new_index = leaf.find(rowid).unwrap_err();
    rows.insert(new_index, (rowid, payload));
    let rows: Vec<(i64, Vec<u8>)> = rows.into_iter().map(|(id, p)| (id, p.to_vec())).collect();

    let at = split_point(&rows, new_index);
    let right_page = pager.num_pages();

    let mut left = LeafMut::init(pager.page_mut(page).map_err(io_err)?);
    for (id, p) in &rows[..at] {
        left.insert(*id, p).expect("left half fits");
    }
    left.set_next_leaf(page_u32(right_page));

    let mut right = LeafMut::init(pager.page_mut(right_page).map_err(io_err)?);
    for (id, p) in &rows[at..] {
        right.insert(*id, p).expect("right half fits");
    }
    right.set_next_leaf(next_leaf);

    Ok(Some(Split {
        key: rows[at - 1].0,
        right: right_page,
    }))
}

/// Where to divide an overflowing leaf's `rows`: `rows[..at]` stay, the rest
/// move right. `new_index` is where the row being inserted landed.
fn split_point(rows: &[(i64, Vec<u8>)], new_index: usize) -> usize {
    // Appending: keep the full page as it is, start the new one with the
    // new row.
    if new_index == rows.len() - 1 {
        return new_index;
    }
    // Otherwise balance the bytes: pick the cut that makes the bigger half
    // as small as possible. With every row within MAX_PAYLOAD, both halves
    // then fit.
    let size = |r: &(i64, Vec<u8>)| 12 + r.1.len();
    let total: usize = rows.iter().map(size).sum();
    let mut left = 0;
    let mut best = (usize::MAX, 1);
    for (i, row) in rows[..rows.len() - 1].iter().enumerate() {
        left += size(row);
        let bigger = left.max(total - left);
        if bigger < best.0 {
            best = (bigger, i + 1);
        }
    }
    best.1
}

fn is_interior<S: Storage>(pager: &mut Pager<S>, page: usize) -> Result<bool, String> {
    Ok(pager.page(page).map_err(io_err)?[0] == interior::INTERIOR_TYPE)
}

fn page_u32(page: usize) -> u32 {
    u32::try_from(page).expect("page number does not fit in u32")
}

fn io_err(e: std::io::Error) -> String {
    format!("I/O error: {e}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pager::MemoryStorage;

    fn new_tree() -> (Pager<MemoryStorage>, usize) {
        let mut pager = Pager::new(MemoryStorage::new());
        let root = create(&mut pager).unwrap();
        (pager, root)
    }

    /// A payload that encodes its rowid, so mixed-up rows are caught.
    fn payload(rowid: i64, len: usize) -> Vec<u8> {
        let mut p = rowid.to_le_bytes().repeat(len / 8 + 1);
        p.truncate(len);
        p
    }

    /// Levels from root to leaf.
    fn depth(pager: &mut Pager<MemoryStorage>, root: usize) -> usize {
        let mut page = root;
        let mut levels = 1;
        while is_interior(pager, page).unwrap() {
            page = Interior::new(pager.page(page).unwrap()).unwrap().child(0);
            levels += 1;
        }
        levels
    }

    /// Deterministic shuffle (no `rand` dependency).
    fn shuffled(n: i64) -> Vec<i64> {
        let mut ids: Vec<i64> = (1..=n).collect();
        let mut state: u64 = 0x2545F4914F6CDD1D;
        for i in (1..ids.len()).rev() {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ids.swap(i, (state >> 33) as usize % (i + 1));
        }
        ids
    }

    fn check(pager: &mut Pager<MemoryStorage>, root: usize, expected: &[(i64, usize)]) {
        let rows = scan(pager, root).unwrap();
        let got: Vec<(i64, usize)> = rows.iter().map(|(id, p)| (*id, p.len())).collect();
        assert_eq!(got, expected);
        for (id, p) in &rows {
            assert_eq!(*p, payload(*id, p.len()), "payload of row {id}");
        }
        assert_eq!(
            last_rowid(pager, root).unwrap(),
            expected.last().map(|r| r.0)
        );
    }

    #[test]
    fn empty_tree() {
        let (mut pager, root) = new_tree();
        assert!(scan(&mut pager, root).unwrap().is_empty());
        assert_eq!(last_rowid(&mut pager, root).unwrap(), None);
    }

    #[test]
    fn sequential_inserts_grow_the_tree() {
        let (mut pager, root) = new_tree();
        let expected: Vec<(i64, usize)> = (1..=5000).map(|id| (id, 50)).collect();
        for &(id, len) in &expected {
            insert(&mut pager, root, id, &payload(id, len)).unwrap();
        }
        check(&mut pager, root, &expected);
        assert_eq!(depth(&mut pager, root), 2);
    }

    #[test]
    fn appending_fills_leaves() {
        let (mut pager, root) = new_tree();
        let per_leaf = (PAGE_SIZE - 12) / (12 + 50);
        let rows = per_leaf * 100;
        for id in 1..=rows as i64 {
            insert(&mut pager, root, id, &payload(id, 50)).unwrap();
        }
        // 100 full leaves, one interior root, and the original root's copy
        // is one of the leaves.
        assert_eq!(pager.num_pages(), 100 + 1);
    }

    #[test]
    fn random_order_with_varied_sizes() {
        let (mut pager, root) = new_tree();
        let mut expected: Vec<(i64, usize)> = shuffled(3000)
            .into_iter()
            .map(|id| (id, (id as usize * 37) % 300))
            .collect();
        for &(id, len) in &expected {
            insert(&mut pager, root, id, &payload(id, len)).unwrap();
        }
        expected.sort();
        check(&mut pager, root, &expected);
    }

    #[test]
    fn three_levels_with_big_rows() {
        let (mut pager, root) = new_tree();
        let mut expected: Vec<(i64, usize)> = shuffled(1500)
            .into_iter()
            .map(|id| (id, MAX_PAYLOAD))
            .collect();
        for &(id, len) in &expected {
            insert(&mut pager, root, id, &payload(id, len)).unwrap();
        }
        expected.sort();
        assert!(depth(&mut pager, root) >= 3, "interior pages split");
        check(&mut pager, root, &expected);
    }

    #[test]
    fn root_page_number_stays_put() {
        let mut pager = Pager::new(MemoryStorage::new());
        let other = create(&mut pager).unwrap();
        let root = create(&mut pager).unwrap();
        for id in 1..=2000 {
            insert(&mut pager, root, id, &payload(id, 40)).unwrap();
        }
        insert(&mut pager, other, 1, b"untouched").unwrap();
        assert_eq!(scan(&mut pager, root).unwrap().len(), 2000);
        assert_eq!(
            scan(&mut pager, other).unwrap(),
            vec![(1, b"untouched".to_vec())]
        );
    }

    #[test]
    fn errors_leave_the_tree_alone() {
        let (mut pager, root) = new_tree();
        for id in 1..=500 {
            insert(&mut pager, root, id, &payload(id, 30)).unwrap();
        }
        let err = insert(&mut pager, root, 250, b"again").unwrap_err();
        assert!(err.contains("already exists"), "{err}");
        let err = insert(&mut pager, root, 501, &vec![0; MAX_PAYLOAD + 1]).unwrap_err();
        assert!(err.contains("bytes"), "{err}");

        insert(&mut pager, root, 501, &payload(501, MAX_PAYLOAD)).unwrap();
        let mut expected: Vec<(i64, usize)> = (1..=500).map(|id| (id, 30)).collect();
        expected.push((501, MAX_PAYLOAD));
        check(&mut pager, root, &expected);
    }

    #[test]
    fn survives_flush_and_reopen() {
        let (mut pager, root) = new_tree();
        for id in shuffled(2000) {
            insert(&mut pager, root, id, &payload(id, 60)).unwrap();
        }
        pager.flush().unwrap();

        let mut pager = Pager::new(pager.into_storage());
        let expected: Vec<(i64, usize)> = (1..=2000).map(|id| (id, 60)).collect();
        check(&mut pager, root, &expected);
    }
}
