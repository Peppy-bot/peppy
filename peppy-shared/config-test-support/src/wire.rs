/// A message of 3 words (24 bytes) whose root holds one list pointer, to
/// `count` items that take no space.
pub fn list_of_empty_items(count: u32) -> Vec<u8> {
    [
        // Segment table: one segment of 2 words.
        &[0, 0, 0, 0, 2, 0, 0, 0][..],
        // Root pointer: struct at offset 0, 0 data words, 1 pointer.
        &[0, 0, 0, 0, 0, 0, 1, 0],
        // List pointer: offset 0, then items of no size and their count.
        &[1, 0, 0, 0],
        &(count << 3).to_le_bytes(),
    ]
    .concat()
}
