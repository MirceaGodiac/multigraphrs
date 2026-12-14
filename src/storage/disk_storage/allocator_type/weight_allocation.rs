use crate::storage::disk_storage::{
    allocator_type::allocation::AllocationType, super_block::SuperBlock,
};

pub struct WeightAllocation<'a> {
    super_block: &'a SuperBlock,
}

impl<'a> WeightAllocation<'a> {
    #[must_use]
    pub fn new(super_block: &'a SuperBlock) -> Self {
        Self { super_block }
    }
}

impl AllocationType for WeightAllocation<'_> {
    fn bump_allocate(&self, size: u64) -> u64 {
        self.super_block.next_free_block_data(size)
    }

    fn bump_end(&self) -> u64 {
        self.super_block.get_bump_data()
    }

    fn try_rewind_bump(&self, expected_end: u64, new_end: u64) -> bool {
        self.super_block.try_rewind_bump_data(expected_end, new_end)
    }

    fn get_ith_header_list(&self, index: u64) -> u64 {
        self.super_block.get_ith_header_weight_data(index)
    }

    fn set_ith_header_list(&self, index: u64, offset: u64) {
        self.super_block.set_new_header_weight_data(index, offset);
    }
}
