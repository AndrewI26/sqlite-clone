//! Interior pages: the signposts of a table's B+tree.
//!
//! An interior page holds no rows. It holds sorted rowid **keys** and the
//! page numbers of its **children**, and tells a lookup which child to
//! descend into. There is always one more child than there are keys:
//!
//! ```text
//!            [ child0 | key0 | child1 | key1 | child2 ]
//!               │               │               │
//!        rowids ≤ key0   key0 < rowids ≤ key1   rowids > key1
//! ```
//!
//! Like [`super::leaf`], this module only interprets the bytes of one page.
//!
//! # Byte layout
//!
//! ```text
//! offset 0   header (8 bytes)
//!              page_type:   u8   always INTERIOR_TYPE
//!              _reserved:   u8
//!              key_count:   u16
//!              right_child: u32  the last child, for rowids > every key
//! offset 8   cells, key_count × 12 bytes, sorted by key
//!              [child: u32][key: i64]   child holds rowids ≤ key
//! ```
//!
//! Every cell is the same size, so unlike a leaf no slot array is needed:
//! cell `i` is simply at `8 + 12 * i`. A page fits [`MAX_KEYS`] keys.
//!
//! Children are addressed by index `0..=key_count()`. Index `key_count()`
//! is the right child, so callers never need to special-case it.

use super::bytes::{read_i64, read_u16, read_u32, write_i64, write_u16, write_u32};
use crate::pager::{PAGE_SIZE, Page};

/// Value of the header's first byte on an interior page.
pub const INTERIOR_TYPE: u8 = 2;

// Byte offsets of the header fields.
const PAGE_TYPE: usize = 0;
const KEY_COUNT: usize = 2;
const RIGHT_CHILD: usize = 4;
const HEADER_SIZE: usize = 8;

/// child (4) + key (8).
const CELL_SIZE: usize = 12;

/// Most keys one interior page can hold.
pub const MAX_KEYS: usize = (PAGE_SIZE - HEADER_SIZE) / CELL_SIZE;

/// Read-only view of an interior page.
pub struct Interior<'a>(&'a Page);

impl<'a> Interior<'a> {
    /// Wrap a page, checking that it really is an interior page.
    pub fn new(page: &'a Page) -> Result<Self, String> {
        check_type(page)?;
        Ok(Self(page))
    }

    pub fn key_count(&self) -> usize {
        read_u16(self.0, KEY_COUNT) as usize
    }

    pub fn is_full(&self) -> bool {
        self.key_count() == MAX_KEYS
    }

    /// The `i`th key. Panics unless `i < key_count()`.
    pub fn key(&self, i: usize) -> i64 {
        assert!(i < self.key_count(), "key {i} out of range");
        read_i64(self.0, cell(i) + 4)
    }

    /// The `i`th child's page number. `i == key_count()` is the right child.
    /// Panics if `i > key_count()`.
    pub fn child(&self, i: usize) -> usize {
        let count = self.key_count();
        assert!(i <= count, "child {i} out of range");
        let at = if i == count { RIGHT_CHILD } else { cell(i) };
        read_u32(self.0, at) as usize
    }

    /// Index of the child whose subtree holds `rowid`: the first key that is
    /// `>= rowid`, or the right child if `rowid` is bigger than every key.
    pub fn child_index(&self, rowid: i64) -> usize {
        let (mut lo, mut hi) = (0, self.key_count());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.key(mid) < rowid {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }
}

/// Mutable view of an interior page.
pub struct InteriorMut<'a>(&'a mut Page);

impl<'a> InteriorMut<'a> {
    /// Wrap a page, checking that it really is an interior page.
    pub fn new(page: &'a mut Page) -> Result<Self, String> {
        check_type(page)?;
        Ok(Self(page))
    }

    /// Turn `page` into an interior page with no keys and a single child.
    pub fn init(page: &'a mut Page, right_child: usize) -> Self {
        page[..HEADER_SIZE].fill(0);
        page[PAGE_TYPE] = INTERIOR_TYPE;
        write_u32(page, RIGHT_CHILD, page_u32(right_child));
        Self(page)
    }

    pub fn as_ref(&self) -> Interior<'_> {
        Interior(self.0)
    }

    /// Append a key, with `child` as the child to its left. The current
    /// right child stays the right child. Used to fill a fresh page in
    /// order; `key` must be bigger than every existing key.
    pub fn push(&mut self, child: usize, key: i64) {
        let count = self.as_ref().key_count();
        assert!(count < MAX_KEYS, "interior page is full");
        assert!(
            count == 0 || self.as_ref().key(count - 1) < key,
            "keys out of order"
        );
        write_cell(self.0, count, child, key);
        write_u16(self.0, KEY_COUNT, (count + 1) as u16);
    }

    /// Record that child `i` was split in two: it keeps the rowids `<= key`
    /// and the new page `right` takes the rest. `right` becomes child
    /// `i + 1` and everything after it moves along by one.
    ///
    /// Panics if the page is full; check [`Interior::is_full`] first.
    pub fn insert_split(&mut self, i: usize, key: i64, right: usize) {
        let node = self.as_ref();
        let count = node.key_count();
        assert!(count < MAX_KEYS, "interior page is full");
        let left = node.child(i);

        // Open a gap at cell i, put (left, key) in it, then point the old
        // child i slot (now i + 1) at the new right page.
        self.0.copy_within(cell(i)..cell(count), cell(i + 1));
        write_cell(self.0, i, left, key);
        write_u16(self.0, KEY_COUNT, (count + 1) as u16);
        self.set_child(i + 1, right);
    }

    /// Point child `i` at `page`. `i == key_count()` sets the right child.
    fn set_child(&mut self, i: usize, page: usize) {
        let count = self.as_ref().key_count();
        assert!(i <= count, "child {i} out of range");
        let at = if i == count { RIGHT_CHILD } else { cell(i) };
        write_u32(self.0, at, page_u32(page));
    }
}

fn check_type(page: &Page) -> Result<(), String> {
    match page[PAGE_TYPE] {
        INTERIOR_TYPE => Ok(()),
        other => Err(format!(
            "expected interior page (type {INTERIOR_TYPE}), found type {other}"
        )),
    }
}

/// Byte offset of cell `i`.
fn cell(i: usize) -> usize {
    HEADER_SIZE + i * CELL_SIZE
}

fn write_cell(page: &mut Page, i: usize, child: usize, key: i64) {
    write_u32(page, cell(i), page_u32(child));
    write_i64(page, cell(i) + 4, key);
}

fn page_u32(page: usize) -> u32 {
    u32::try_from(page).expect("page number does not fit in u32")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_page() -> Box<Page> {
        Box::new([0; PAGE_SIZE])
    }

    /// `(children, keys)` of a page.
    fn contents(page: &Interior) -> (Vec<usize>, Vec<i64>) {
        let n = page.key_count();
        (
            (0..=n).map(|i| page.child(i)).collect(),
            (0..n).map(|i| page.key(i)).collect(),
        )
    }

    #[test]
    fn init_has_one_child() {
        let mut page = empty_page();
        let node = InteriorMut::init(&mut page, 7);
        let node = node.as_ref();
        assert_eq!(contents(&node), (vec![7], vec![]));
        assert_eq!(node.child_index(i64::MIN), 0);
        assert_eq!(node.child_index(i64::MAX), 0);
    }

    #[test]
    fn rejects_other_pages() {
        let mut page = empty_page();
        assert!(Interior::new(&page).is_err());
        page[0] = super::super::leaf::LEAF_TYPE;
        assert!(InteriorMut::new(&mut page).is_err());
        InteriorMut::init(&mut page, 1);
        assert!(Interior::new(&page).is_ok());
    }

    #[test]
    fn exact_bytes() {
        let mut page = empty_page();
        let mut node = InteriorMut::init(&mut page, 9);
        node.push(3, 100);
        assert_eq!(
            &page[..HEADER_SIZE + CELL_SIZE],
            &[
                INTERIOR_TYPE,
                0,
                1,
                0, // type, reserved, key_count
                9,
                0,
                0,
                0, // right child
                3,
                0,
                0,
                0, // child 0
                100,
                0,
                0,
                0,
                0,
                0,
                0,
                0, // key 0
            ]
        );
    }

    #[test]
    fn child_index_follows_keys() {
        let mut page = empty_page();
        let mut node = InteriorMut::init(&mut page, 4);
        node.push(1, 10);
        node.push(2, 20);
        node.push(3, 30);
        let node = node.as_ref();
        assert_eq!(contents(&node), (vec![1, 2, 3, 4], vec![10, 20, 30]));

        // A key's own rowid goes to the child on its left.
        for (rowid, child) in [(-5, 0), (10, 0), (11, 1), (20, 1), (30, 2), (31, 3)] {
            assert_eq!(node.child_index(rowid), child, "rowid {rowid}");
        }
    }

    #[test]
    fn insert_split_in_the_middle_and_at_the_end() {
        let mut page = empty_page();
        let mut node = InteriorMut::init(&mut page, 2);
        node.push(1, 10);
        // children [1, 2], keys [10]

        node.insert_split(0, 5, 8); // child 1 split at 5 into 1 and 8
        assert_eq!(contents(&node.as_ref()), (vec![1, 8, 2], vec![5, 10]));

        node.insert_split(2, 15, 9); // the right child split
        assert_eq!(
            contents(&node.as_ref()),
            (vec![1, 8, 2, 9], vec![5, 10, 15])
        );
    }

    #[test]
    fn fills_to_max_keys() {
        let mut page = empty_page();
        let mut node = InteriorMut::init(&mut page, 0);
        for k in 0..MAX_KEYS {
            assert!(!node.as_ref().is_full());
            node.push(k + 1, k as i64);
        }
        assert!(node.as_ref().is_full());
        assert_eq!(MAX_KEYS, 340);
    }

    #[test]
    #[should_panic(expected = "full")]
    fn insert_split_on_full_page_panics() {
        let mut page = empty_page();
        let mut node = InteriorMut::init(&mut page, 0);
        for k in 0..MAX_KEYS {
            node.push(k + 1, k as i64 * 10);
        }
        node.insert_split(0, 5, 999);
    }

    #[test]
    #[should_panic(expected = "out of order")]
    fn push_out_of_order_panics() {
        let mut page = empty_page();
        let mut node = InteriorMut::init(&mut page, 0);
        node.push(1, 10);
        node.push(2, 5);
    }
}
