/// Accumulates a `VICTORY2` pack index table before writing payload bytes.
pub(super) struct Writer {
    pub(super) list: Vec<u8>,
    place: u64,
}

impl Writer {
    pub(super) fn new(count: usize) -> Self {
        let mut list = crate::native_pack::MAGIC.to_vec();
        list.extend((count as u32).to_le_bytes());
        list.extend([0; 4]);
        Self { list, place: (crate::native_pack::HEAD + crate::native_pack::ENTRY * count) as u64 }
    }

    pub(super) fn add(&mut self, (hash, stage, form): (u64, u8, u8), mark: [u8; 16], check: [u8; 8], bindings: u32, code: u32) {
        self.list.extend(hash.to_le_bytes());
        self.list.extend([stage, form, 0, 0]);
        self.list.extend(code.to_le_bytes());
        self.list.extend(self.place.to_le_bytes());
        self.list.extend(mark);
        self.list.extend(check);
        self.list.extend(bindings.to_le_bytes());
        self.list.extend([0; 4]);
        self.place += u64::from(bindings) + u64::from(code);
    }
}
