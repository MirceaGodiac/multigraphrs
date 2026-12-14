use crate::storage::disk_storage::{
    allocator_type::allocation::AllocationType, super_block::SuperBlock,
};

pub struct StructureAllocation<'a> {
    super_block: &'a SuperBlock,
}

impl<'a> StructureAllocation<'a> {
    #[must_use]
    pub fn new(super_block: &'a SuperBlock) -> Self {
        Self { super_block }
    }
}

impl AllocationType for StructureAllocation<'_> {
    fn get_ith_header_list(&self, index: u64) -> u64 {
        self.super_block.get_ith_header_structure(index)
    }

    fn set_ith_header_list(&self, index: u64, offset: u64) {
        self.super_block.set_new_header_structure(index, offset);
    }

    fn bump_allocate(&self, size: u64) -> u64 {
        self.super_block.next_free_block_structure(size)
    }

    fn bump_end(&self) -> u64 {
        self.super_block.get_bump_structure()
    }

    fn try_rewind_bump(&self, expected_end: u64, new_end: u64) -> bool {
        self.super_block
            .try_rewind_bump_structure(expected_end, new_end)
    }
}
