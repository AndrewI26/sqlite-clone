//! Leaf pages: the pages of a table's B+tree that hold the actual rows.
//!
//! # What a leaf page is
//!
//! A leaf page stores up to a page's worth of rows. Each row is a **cell**:
//! a `rowid` (the row's unique integer key) plus a **payload** (the row's
//! column values, already encoded by [`crate::record::encode`]). Cells can
//! be looked up by rowid and read back in rowid order.
//!
//! # Where it fits
//!
//! ```text
//! B+tree      decides *which* page a row goes in, splits full pages
//!   leaf.rs   lays out rows *inside* one page        ← this module
//! Pager       loads and saves whole 4 KiB pages
//! ```
//!
//! This module only interprets the bytes of a single page. It never calls
//! the pager and knows nothing about SQL or columns; payloads are opaque
//! bytes. Callers get a page from the pager and wrap it:
//!
//! ```ignore
//! let mut leaf = LeafMut::init(pager.page_mut(n)?); // make page n an empty leaf
//! leaf.insert(1, &record::encode(&row))?;
//!
//! let leaf = Leaf::new(pager.page(n)?)?;            // read it back
//! for (rowid, payload) in leaf.iter() { /* decode payload */ }
//! ```
//!
//! [`Leaf`] wraps `&Page` for reading; [`LeafMut`] wraps `&mut Page` for
//! writing. Splitting the two means a read never marks the page dirty.
//!
//! # Byte layout (a "slotted page")
//!
//! ```text
//! offset 0   header (12 bytes)
//!              page_type:          u8   always LEAF_TYPE
//!              _reserved:          u8
//!              cell_count:         u16  number of rows in the page
//!              cell_content_start: u16  offset of the lowest cell (PAGE_SIZE when empty)
//!              _reserved:          u16
//!              next_leaf:          u32  page number of the right sibling, 0 = none
//! offset 12  slot array                                         grows →
//!              cell_count × u16, each the offset of one cell,
//!              ordered by that cell's rowid
//!            free space
//!            cells                                              ← grows
//!              packed against the end of the page, in insertion order,
//!              each [rowid: i64][payload len: u16][payload bytes]
//! offset 4096
//! ```
//!
//! All integers are little-endian.
//!
//! **Why two regions?** Cells vary in size, so keeping *them* sorted would
//! mean moving lots of bytes on every insert. Instead the cells sit wherever
//! they were written and only the small fixed-size slot array is kept
//! sorted. The `i`th slot points at the `i`th smallest rowid, which makes
//! binary search and in-order scans easy, and an insert only shifts a few
//! 2-byte slots. The slots grow from the front and the cells from the back;
//! the page is full when the two would meet.
//!
//! # Invariants
//!
//! - Rowids are unique within a page, and the slots are sorted by rowid.
//! - `free_space() == cell_content_start - (12 + 2 * cell_count)`.
//! - A failed insert ([`InsertError`]) leaves the page byte-for-byte unchanged.
//!
//! # Not handled yet
//!
//! - **Deleting rows.** That will leave holes between cells, so it will need
//!   a compaction step that repacks them (milestone 8).
//! - **Splitting** a full page belongs to the B+tree layer (milestone 5).
//!   `next_leaf` is already in the header so the format won't change then.
//! - **Rows bigger than a page.** These just return [`InsertError::Full`],
//!   even on an empty page.

use crate::pager::{PAGE_SIZE, Page};

/// Value of the header's first byte on a leaf page. A zeroed page (type 0)
/// is not a leaf until [`LeafMut::init`] is called on it.
pub const LEAF_TYPE: u8 = 1;

// Byte offsets of the header fields.
const PAGE_TYPE: usize = 0;
const CELL_COUNT: usize = 2;
const CONTENT_START: usize = 4;
const NEXT_LEAF: usize = 8;
const HEADER_SIZE: usize = 12;

const SLOT_SIZE: usize = 2;
/// rowid (8) + payload length (2).
const CELL_HEADER_SIZE: usize = 10;

/// Why [`LeafMut::insert`] refused a row. The page is unchanged either way.
#[derive(Debug, PartialEq, Eq)]
pub enum InsertError {
    /// Not enough free space for the cell and its slot.
    Full,
    /// A row with this rowid is already in the page.
    DuplicateKey,
}

/// Read-only view of a leaf page.
///
/// Cells are addressed by index `0..cell_count()` in rowid order, so index 0
/// is always the smallest rowid. Methods that take an index panic if it is
/// out of range.
pub struct Leaf<'a>(&'a Page);

impl<'a> Leaf<'a> {
    /// Wrap a page, checking that it really is a leaf.
    pub fn new(page: &'a Page) -> Result<Self, String> {
        check_type(page)?;
        Ok(Self(page))
    }

    /// Number of rows in the page.
    pub fn cell_count(&self) -> usize {
        read_u16(self.0, CELL_COUNT) as usize
    }

    /// Page number of the leaf to the right of this one, or 0 if there is
    /// none. Lets a table scan walk from leaf to leaf without going back up
    /// the tree. (Page 0 can never be a right sibling, so 0 is free to mean
    /// "none".)
    pub fn next_leaf(&self) -> u32 {
        read_u32(self.0, NEXT_LEAF)
    }

    /// Bytes between the end of the slot array and the first cell. Inserting
    /// a row with an `n`-byte payload uses `2 + 10 + n` of them (slot, cell
    /// header, payload).
    pub fn free_space(&self) -> usize {
        content_start(self.0) - (HEADER_SIZE + self.cell_count() * SLOT_SIZE)
    }

    /// Rowid of the `i`th cell in rowid order.
    pub fn rowid(&self, i: usize) -> i64 {
        read_i64(self.0, self.cell_offset(i))
    }

    /// Record bytes of the `i`th cell in rowid order.
    pub fn payload(&self, i: usize) -> &'a [u8] {
        let offset = self.cell_offset(i);
        let len = read_u16(self.0, offset + 8) as usize;
        let start = offset + CELL_HEADER_SIZE;
        &self.0[start..start + len]
    }

    /// Binary search by rowid, with the same contract as `slice::binary_search`:
    /// `Ok(i)` if found at index `i`, `Err(i)` with the index to insert at.
    pub fn find(&self, rowid: i64) -> Result<usize, usize> {
        let (mut lo, mut hi) = (0, self.cell_count());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match self.rowid(mid).cmp(&rowid) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Ok(mid),
            }
        }
        Err(lo)
    }

    /// `(rowid, payload)` for every cell, in rowid order.
    pub fn iter(&self) -> impl Iterator<Item = (i64, &'a [u8])> + '_ {
        (0..self.cell_count()).map(|i| (self.rowid(i), self.payload(i)))
    }

    /// Where the `i`th cell (in rowid order) starts, read from slot `i`.
    fn cell_offset(&self, i: usize) -> usize {
        assert!(i < self.cell_count(), "cell {i} out of range");
        read_u16(self.0, HEADER_SIZE + i * SLOT_SIZE) as usize
    }
}

/// Mutable view of a leaf page. Use [`LeafMut::as_ref`] to call the read
/// methods of [`Leaf`] on it.
pub struct LeafMut<'a>(&'a mut Page);

impl<'a> LeafMut<'a> {
    /// Wrap a page, checking that it really is a leaf.
    pub fn new(page: &'a mut Page) -> Result<Self, String> {
        check_type(page)?;
        Ok(Self(page))
    }

    /// Turn `page` into an empty leaf. Only the header is rewritten; the old
    /// bytes elsewhere stay, but nothing points at them any more.
    pub fn init(page: &'a mut Page) -> Self {
        page[..HEADER_SIZE].fill(0);
        page[PAGE_TYPE] = LEAF_TYPE;
        write_u16(page, CONTENT_START, PAGE_SIZE as u16);
        Self(page)
    }

    /// Borrow this page as a read-only [`Leaf`].
    pub fn as_ref(&self) -> Leaf<'_> {
        Leaf(self.0)
    }

    /// Set the right-sibling pointer; see [`Leaf::next_leaf`].
    pub fn set_next_leaf(&mut self, page: u32) {
        write_u32(self.0, NEXT_LEAF, page);
    }

    /// Add a row to the page.
    ///
    /// The new cell is written just below the existing cells, then a slot
    /// pointing at it is inserted into the slot array at the position that
    /// keeps rowids sorted. Existing cells are never moved.
    ///
    /// Returns [`InsertError::DuplicateKey`] if `rowid` is already present,
    /// or [`InsertError::Full`] if the cell plus its slot don't fit in
    /// [`Leaf::free_space`]. On error the page is not modified.
    pub fn insert(&mut self, rowid: i64, payload: &[u8]) -> Result<(), InsertError> {
        let leaf = self.as_ref();
        let index = match leaf.find(rowid) {
            Ok(_) => return Err(InsertError::DuplicateKey),
            Err(i) => i,
        };
        let count = leaf.cell_count();
        let cell_size = CELL_HEADER_SIZE + payload.len();
        if SLOT_SIZE + cell_size > leaf.free_space() {
            return Err(InsertError::Full);
        }

        // Write the cell just below the existing ones.
        let offset = content_start(self.0) - cell_size;
        write_i64(self.0, offset, rowid);
        write_u16(self.0, offset + 8, payload.len() as u16);
        self.0[offset + CELL_HEADER_SIZE..offset + cell_size].copy_from_slice(payload);
        write_u16(self.0, CONTENT_START, offset as u16);

        // Shift slots `index..` right by one and point the gap at the new cell.
        let slot = HEADER_SIZE + index * SLOT_SIZE;
        let slots_end = HEADER_SIZE + count * SLOT_SIZE;
        self.0.copy_within(slot..slots_end, slot + SLOT_SIZE);
        write_u16(self.0, slot, offset as u16);
        write_u16(self.0, CELL_COUNT, (count + 1) as u16);
        Ok(())
    }
}

fn check_type(page: &Page) -> Result<(), String> {
    match page[PAGE_TYPE] {
        LEAF_TYPE => Ok(()),
        other => Err(format!(
            "expected leaf page (type {LEAF_TYPE}), found type {other}"
        )),
    }
}

fn content_start(page: &Page) -> usize {
    read_u16(page, CONTENT_START) as usize
}

fn read_u16(page: &Page, at: usize) -> u16 {
    u16::from_le_bytes(page[at..at + 2].try_into().unwrap())
}

fn read_u32(page: &Page, at: usize) -> u32 {
    u32::from_le_bytes(page[at..at + 4].try_into().unwrap())
}

fn read_i64(page: &Page, at: usize) -> i64 {
    i64::from_le_bytes(page[at..at + 8].try_into().unwrap())
}

fn write_u16(page: &mut Page, at: usize, value: u16) {
    page[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn write_u32(page: &mut Page, at: usize, value: u32) {
    page[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn write_i64(page: &mut Page, at: usize, value: i64) {
    page[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pager::storage::test_util::TempPath;
    use crate::pager::{FileStorage, MemoryStorage, Pager};
    use crate::parser::ast::Value;
    use crate::record;

    fn empty_page() -> Box<Page> {
        Box::new([0; PAGE_SIZE])
    }

    fn rows(leaf: &Leaf) -> Vec<(i64, Vec<u8>)> {
        leaf.iter().map(|(id, p)| (id, p.to_vec())).collect()
    }

    #[test]
    fn init_makes_an_empty_leaf() {
        let mut page = empty_page();
        page.fill(0xAB); // junk from a previous use
        let leaf = LeafMut::init(&mut page);
        let leaf = leaf.as_ref();
        assert_eq!(leaf.cell_count(), 0);
        assert_eq!(leaf.free_space(), PAGE_SIZE - HEADER_SIZE);
        assert_eq!(leaf.next_leaf(), 0);
        assert_eq!(leaf.iter().count(), 0);
        assert_eq!(leaf.find(42), Err(0));
    }

    #[test]
    fn rejects_non_leaf_pages() {
        let mut page = empty_page();
        assert!(Leaf::new(&page).is_err(), "zeroed page is not a leaf");
        assert!(LeafMut::new(&mut page).is_err());
        LeafMut::init(&mut page);
        assert!(Leaf::new(&page).is_ok());
    }

    #[test]
    fn exact_bytes() {
        let mut page = empty_page();
        let mut leaf = LeafMut::init(&mut page);
        leaf.insert(7, b"hi").unwrap();
        leaf.set_next_leaf(3);

        let cell = PAGE_SIZE - 12; // 10-byte cell header + 2 payload bytes
        let mut header = vec![LEAF_TYPE, 0, 1, 0];
        header.extend((cell as u16).to_le_bytes()); // content start
        header.extend([0, 0, 3, 0, 0, 0]); // reserved, next_leaf
        header.extend((cell as u16).to_le_bytes()); // slot 0
        assert_eq!(&page[..HEADER_SIZE + 2], header.as_slice());
        assert_eq!(
            &page[cell..],
            &[7, 0, 0, 0, 0, 0, 0, 0, 2, 0, b'h', b'i'][..]
        );
    }

    #[test]
    fn out_of_order_inserts_come_back_sorted() {
        let mut page = empty_page();
        let mut leaf = LeafMut::init(&mut page);
        leaf.insert(5, b"five").unwrap();
        leaf.insert(1, b"one").unwrap();
        leaf.insert(3, b"three").unwrap();
        leaf.insert(-10, b"minus ten").unwrap();
        leaf.insert(i64::MAX, b"max").unwrap();

        assert_eq!(
            rows(&leaf.as_ref()),
            vec![
                (-10, b"minus ten".to_vec()),
                (1, b"one".to_vec()),
                (3, b"three".to_vec()),
                (5, b"five".to_vec()),
                (i64::MAX, b"max".to_vec()),
            ]
        );
    }

    #[test]
    fn find_reports_position() {
        let mut page = empty_page();
        let mut leaf = LeafMut::init(&mut page);
        for id in [10, 20, 30] {
            leaf.insert(id, b"").unwrap();
        }
        let leaf = leaf.as_ref();
        assert_eq!(leaf.find(10), Ok(0));
        assert_eq!(leaf.find(30), Ok(2));
        assert_eq!(leaf.find(5), Err(0));
        assert_eq!(leaf.find(25), Err(2));
        assert_eq!(leaf.find(99), Err(3));
    }

    #[test]
    fn duplicate_rowid_is_rejected_and_page_unchanged() {
        let mut page = empty_page();
        let mut leaf = LeafMut::init(&mut page);
        leaf.insert(1, b"first").unwrap();
        let before = *leaf.0;
        assert_eq!(leaf.insert(1, b"second"), Err(InsertError::DuplicateKey));
        assert_eq!(*leaf.0, before);
    }

    #[test]
    fn empty_payload() {
        let mut page = empty_page();
        let mut leaf = LeafMut::init(&mut page);
        leaf.insert(1, b"").unwrap();
        leaf.insert(2, b"x").unwrap();
        assert_eq!(rows(&leaf.as_ref()), vec![(1, vec![]), (2, b"x".to_vec())]);
    }

    #[test]
    fn fills_up_exactly() {
        let payload = [0xCD; 20];
        let per_row = SLOT_SIZE + CELL_HEADER_SIZE + payload.len();
        let capacity = (PAGE_SIZE - HEADER_SIZE) / per_row;

        let mut page = empty_page();
        let mut leaf = LeafMut::init(&mut page);
        for id in 0..capacity as i64 {
            leaf.insert(id, &payload).unwrap();
        }
        assert_eq!(
            leaf.as_ref().free_space(),
            (PAGE_SIZE - HEADER_SIZE) % per_row
        );

        let before = *leaf.0;
        assert_eq!(leaf.insert(-1, &payload), Err(InsertError::Full));
        assert_eq!(*leaf.0, before, "a failed insert changes nothing");

        let leaf = leaf.as_ref();
        assert_eq!(leaf.cell_count(), capacity);
        assert!(leaf.iter().all(|(_, p)| p == payload));
    }

    #[test]
    fn row_that_exactly_fits_an_empty_page() {
        let max = PAGE_SIZE - HEADER_SIZE - SLOT_SIZE - CELL_HEADER_SIZE;
        let mut page = empty_page();
        let mut leaf = LeafMut::init(&mut page);
        assert_eq!(leaf.insert(1, &vec![1; max + 1]), Err(InsertError::Full));
        leaf.insert(1, &vec![1; max]).unwrap();
        assert_eq!(leaf.as_ref().free_space(), 0);
        assert_eq!(leaf.as_ref().payload(0).len(), max);
    }

    #[test]
    fn stores_encoded_records() {
        let row = vec![Value::Int(1), Value::Str("alice".into())];
        let mut page = empty_page();
        let mut leaf = LeafMut::init(&mut page);
        leaf.insert(1, &record::encode(&row)).unwrap();
        assert_eq!(record::decode(leaf.as_ref().payload(0)).unwrap(), row);
    }

    #[test]
    fn survives_flush_and_reopen() {
        let mut pager = Pager::new(MemoryStorage::new());
        let mut leaf = LeafMut::init(pager.page_mut(1).unwrap());
        leaf.insert(2, b"bob").unwrap();
        leaf.insert(1, b"alice").unwrap();
        leaf.set_next_leaf(4);
        pager.flush().unwrap();

        let mut pager = Pager::new(pager.into_storage());
        let leaf = Leaf::new(pager.page(1).unwrap()).unwrap();
        assert_eq!(leaf.next_leaf(), 4);
        assert_eq!(
            rows(&leaf),
            vec![(1, b"alice".to_vec()), (2, b"bob".to_vec())]
        );
    }

    #[test]
    fn survives_reopen_on_disk() {
        let path = TempPath::new();
        {
            let mut pager = Pager::new(FileStorage::open(&path).unwrap());
            let mut leaf = LeafMut::init(pager.page_mut(0).unwrap());
            leaf.insert(9, b"on disk").unwrap();
            pager.flush().unwrap();
        }
        let mut pager = Pager::new(FileStorage::open(&path).unwrap());
        let leaf = Leaf::new(pager.page(0).unwrap()).unwrap();
        assert_eq!(rows(&leaf), vec![(9, b"on disk".to_vec())]);
    }
}
