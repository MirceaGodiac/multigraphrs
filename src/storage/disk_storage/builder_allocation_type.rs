use crate::storage::disk_storage::{
    allocator_type::{
        allocation::AllocationType, reverse_allocation::ReverseAllocation,
        structure_allocation::StructureAllocation, weight_allocation::WeightAllocation,
    },
    super_block::SuperBlock,
    wal::FileId,
};

pub enum AllocatorStrategy<'a> {
    Structure(StructureAllocation<'a>),
    Reverse(ReverseAllocation<'a>),
    Weight(WeightAllocation<'a>),
}

impl AllocationType for AllocatorStrategy<'_> {
    fn get_ith_header_list(&self, index: u64) -> u64 {
        match self {
            Self::Structure(a) => a.get_ith_header_list(index),
            Self::Reverse(a) => a.get_ith_header_list(index),
            Self::Weight(a) => a.get_ith_header_list(index),
        }
    }

    fn set_ith_header_list(&self, index: u64, offset: u64) {
        match self {
            Self::Structure(a) => a.set_ith_header_list(index, offset),
            Self::Reverse(a) => a.set_ith_header_list(index, offset),
            Self::Weight(a) => a.set_ith_header_list(index, offset),
        }
    }

    fn bump_allocate(&self, size: u64) -> u64 {
        match self {
            Self::Structure(a) => a.bump_allocate(size),
            Self::Reverse(a) => a.bump_allocate(size),
            Self::Weight(a) => a.bump_allocate(size),
        }
    }

    fn bump_end(&self) -> u64 {
        match self {
            Self::Structure(a) => a.bump_end(),
            Self::Reverse(a) => a.bump_end(),
            Self::Weight(a) => a.bump_end(),
        }
    }

    fn try_rewind_bump(&self, expected_end: u64, new_end: u64) -> bool {
        match self {
            Self::Structure(a) => a.try_rewind_bump(expected_end, new_end),
            Self::Reverse(a) => a.try_rewind_bump(expected_end, new_end),
            Self::Weight(a) => a.try_rewind_bump(expected_end, new_end),
        }
    }
}

impl<'a> AllocatorStrategy<'a> {
    #[must_use]
    pub fn new(file_id: FileId, super_block: &'a SuperBlock) -> Self {
        match file_id {
            FileId::Structure => Self::Structure(StructureAllocation::new(super_block)),
            FileId::Reverse => Self::Reverse(ReverseAllocation::new(super_block)),
            FileId::Data => Self::Weight(WeightAllocation::new(super_block)),
            _ => panic!("Unsupported file id"),
        }
    }
}
