//! Little-endian integer reads and writes at a byte offset in a page, shared
//! by every page format. They panic if the value would run past the page.

use crate::pager::Page;

pub fn read_u16(page: &Page, at: usize) -> u16 {
    u16::from_le_bytes(page[at..at + 2].try_into().unwrap())
}

pub fn read_u32(page: &Page, at: usize) -> u32 {
    u32::from_le_bytes(page[at..at + 4].try_into().unwrap())
}

pub fn read_i64(page: &Page, at: usize) -> i64 {
    i64::from_le_bytes(page[at..at + 8].try_into().unwrap())
}

pub fn write_u16(page: &mut Page, at: usize, value: u16) {
    page[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

pub fn write_u32(page: &mut Page, at: usize, value: u32) {
    page[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

pub fn write_i64(page: &mut Page, at: usize, value: i64) {
    page[at..at + 8].copy_from_slice(&value.to_le_bytes());
}
