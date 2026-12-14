use std::sync::atomic::{AtomicU32, Ordering};

use crate::core::db_error::DbError;
use crate::storage::disk_storage::allocator_type::allocation::AllocationType;
use crate::storage::disk_storage::builder_allocation_type::AllocatorStrategy;
use crate::storage::disk_storage::disk_edge::DiskEdge;
use crate::storage::disk_storage::file_manager::FileManager;
use crate::storage::disk_storage::super_block::{NUMBER_OF_BUCKETS, SuperBlock};
use crate::storage::disk_storage::wal::{FileId, WalTransaction};

const NUMBER_OF_LINKED_LIST: u32 = 7;
const MIN_SIZE: u32 = 7;
const DISK_EDGE_SIZE: usize = size_of::<DiskEdge>();
/// Intrusive free-block header: `DiskEdge` (24B) + `prev` (8B) + `salted_magic` (8B) = 40B.
/// Combined with the 24B back boundary tag, this fits cleanly in any block >= 64B.
const LINK_HEADER_SIZE: usize = DISK_EDGE_SIZE + 16;
const FREE_LINK_MAGIC: u64 = 0x4D47_5246_4652_4545; // "MGRFFREE"

#[inline]
const fn salted_magic(offset: u64, size: u64) -> u64 {
    FREE_LINK_MAGIC ^ offset.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ size.rotate_left(17)
}

/// Manages segregated power-of-2 free lists with O(1) bidirectional coalescing
/// and bump-pointer tail-trimming for disk storage backing files.
///
/// # Free Block Layout (every free block is >= 64 bytes)
/// ```text
/// [0..24]          Front boundary tag: DiskEdge { weight_offset: next, weight_len: size, node: u64::MAX }
/// [24..32]         prev_offset (u64::MAX if head of bucket)
/// [32..40]         salted_magic(offset, size)
/// [size-24..size]  Back boundary tag: identical 24-byte DiskEdge
/// ```
pub struct AllocatedStruct<'a> {
    pub(crate) file_manager: &'a mut FileManager,
    pub(crate) tx: Option<&'a mut WalTransaction>,
    pub(crate) file_id: FileId,
    pub(crate) allocator_strategy: AllocatorStrategy<'a>,
    pub(crate) min_size: AtomicU32,
    pub(crate) number_link_list: AtomicU32,
}

impl<'a> AllocatedStruct<'a> {
    /// Creates a new [`AllocatedStruct`] bound to a backing file, superblock, and optional WAL tx.
    #[must_use]
    pub fn new(
        file_manager: &'a mut FileManager,
        super_block: &'a SuperBlock,
        tx: Option<&'a mut WalTransaction>,
        file_id: FileId,
    ) -> Self {
        let (default_min, default_buckets) = match file_id {
            FileId::Data => (6, 3),
            _ => (MIN_SIZE, NUMBER_OF_LINKED_LIST),
        };
        Self {
            file_manager,
            tx,
            file_id,
            allocator_strategy: AllocatorStrategy::new(file_id, super_block),
            min_size: AtomicU32::new(default_min),
            number_link_list: AtomicU32::new(default_buckets),
        }
    }

    /// Overrides the base `log2(min_block_size)` (e.g., `6` for 64B weight blocks vs `7` for 128B structure blocks).
    pub fn change_min_size(&self, min_size: u32) {
        self.min_size.store(min_size, Ordering::Release);
    }

    #[must_use]
    pub fn get_min_size(&self) -> u32 {
        self.min_size.load(Ordering::Relaxed)
    }

    /// Overrides the number of segregated free-list buckets for this allocator instance.
    pub fn change_number_link_list(&self, number_link_list: u32) {
        self.number_link_list
            .store(number_link_list, Ordering::Release);
    }

    #[must_use]
    pub fn get_number_link_list(&self) -> u64 {
        u64::from(self.number_link_list.load(Ordering::Relaxed))
    }

    #[inline]
    fn min_block_size(&self) -> u64 {
        1u64 << self.get_min_size()
    }

    /// Maps an allocation `size` to its segregated free-list bucket index.
    #[must_use]
    pub fn find_index(&self, size: &u64) -> u64 {
        let min_shift = self.get_min_size();
        let min_block = 1u64 << min_shift;
        if *size <= min_block {
            return 0;
        }
        let aux = *size >> min_shift;
        let index = u64::from(u64::BITS - 1 - aux.leading_zeros());
        index.min(self.get_number_link_list() - 1)
    }

    fn read_bytes_at(&self, offset: u64, dst: &mut [u8]) -> Result<(), DbError> {
        let end = offset
            .checked_add(dst.len() as u64)
            .ok_or(DbError::OutOfBoundIndexing {
                offset,
                len: dst.len() as u64,
            })?;
        self.file_manager.reading_bytes(offset, end, |b| {
            dst.copy_from_slice(b);
        })?;
        if let Some(transaction) = self.tx.as_ref() {
            transaction.apply_overlay(self.file_id, offset, dst);
        }
        Ok(())
    }

    fn write_bytes_at(&mut self, offset: u64, bytes: &[u8]) -> Result<(), DbError> {
        if let Some(ref mut t) = self.tx {
            t.write_bytes(self.file_id, offset, bytes);
        } else {
            let end = offset
                .checked_add(bytes.len() as u64)
                .ok_or(DbError::CorruptOffset { offset })?;
            self.file_manager.ensure_capacity(end)?;
            self.file_manager
                .writing_bytes_to_mmap(offset, end, bytes)?;
        }
        Ok(())
    }

    fn write_disk_edges(
        &mut self,
        start_offset: u64,
        end_offset: u64,
        disk_edge: &DiskEdge,
    ) -> Result<(), DbError> {
        let edge_bytes = disk_edge.convert_into_bytes();
        self.write_bytes_at(start_offset, edge_bytes)?;
        self.write_bytes_at(end_offset - DISK_EDGE_SIZE as u64, edge_bytes)?;
        Ok(())
    }

    fn write_free_block_entry(
        &mut self,
        offset: u64,
        size: u64,
        prev: u64,
        next: u64,
    ) -> Result<(), DbError> {
        let disk_edge = DiskEdge::new(next, size, u64::MAX);
        let mut header = [0u8; LINK_HEADER_SIZE];
        if let Some(front_slot) = header.get_mut(..DISK_EDGE_SIZE) {
            front_slot.copy_from_slice(disk_edge.convert_into_bytes());
        }
        if let Some(prev_slot) = header.get_mut(DISK_EDGE_SIZE..DISK_EDGE_SIZE + 8) {
            prev_slot.copy_from_slice(&prev.to_le_bytes());
        }
        if let Some(magic_slot) = header.get_mut(DISK_EDGE_SIZE + 8..LINK_HEADER_SIZE) {
            magic_slot.copy_from_slice(&salted_magic(offset, size).to_le_bytes());
        }
        self.write_bytes_at(offset, &header)?;
        self.write_bytes_at(
            offset + size - DISK_EDGE_SIZE as u64,
            disk_edge.convert_into_bytes(),
        )?;
        Ok(())
    }

    fn read_disk_edge(&self, offset: u64) -> Result<DiskEdge, DbError> {
        let mut buf = [0u8; DISK_EDGE_SIZE];
        self.read_bytes_at(offset, &mut buf)?;
        Ok(bytemuck::pod_read_unaligned::<DiskEdge>(&buf))
    }

    fn read_link_header(&self, offset: u64) -> Result<(DiskEdge, u64, u64), DbError> {
        let mut buf = [0u8; LINK_HEADER_SIZE];
        self.read_bytes_at(offset, &mut buf)?;
        let front_slice = buf
            .get(..DISK_EDGE_SIZE)
            .ok_or(DbError::AllocatorError)?;
        let prev_slice = buf
            .get(DISK_EDGE_SIZE..DISK_EDGE_SIZE + 8)
            .ok_or(DbError::AllocatorError)?;
        let magic_slice = buf
            .get(DISK_EDGE_SIZE + 8..LINK_HEADER_SIZE)
            .ok_or(DbError::AllocatorError)?;
        let front = bytemuck::pod_read_unaligned::<DiskEdge>(front_slice);
        let prev = u64::from_le_bytes(prev_slice.try_into().map_err(|_| DbError::AllocatorError)?);
        let magic = u64::from_le_bytes(magic_slice.try_into().map_err(|_| DbError::AllocatorError)?);
        Ok((front, prev, magic))
    }

    fn update_prev_if_linked(&mut self, offset: u64, new_prev: u64) -> Result<(), DbError> {
        if offset == u64::MAX {
            return Ok(());
        }
        let file_len = self.file_manager.file_len()?;
        if offset.saturating_add(LINK_HEADER_SIZE as u64) > file_len {
            return Ok(());
        }
        let Ok((front, _, magic)) = self.read_link_header(offset) else {
            return Ok(());
        };
        if front.node == u64::MAX
            && front.weight_len >= self.min_block_size()
            && front.weight_len.is_power_of_two()
            && magic == salted_magic(offset, front.weight_len)
        {
            self.write_bytes_at(offset + DISK_EDGE_SIZE as u64, &new_prev.to_le_bytes())?;
        }
        Ok(())
    }

    fn push_free_block(&mut self, offset: u64, size: u64) -> Result<(), DbError> {
        let bucket = self.find_index(&size);
        let old_head = self.allocator_strategy.get_ith_header_list(bucket);
        self.write_free_block_entry(offset, size, u64::MAX, old_head)?;
        self.update_prev_if_linked(old_head, offset)?;
        self.allocator_strategy.set_ith_header_list(bucket, offset);
        Ok(())
    }

    fn push_free_chain(&mut self, bucket: u64, blocks: &[(u64, u64)]) -> Result<(), DbError> {
        let (Some(&(first_off, _)), Some(&(last_off, _))) = (blocks.first(), blocks.last()) else {
            return Ok(());
        };
        let old_head = self.allocator_strategy.get_ith_header_list(bucket);
        for (idx, &(off, size)) in blocks.iter().enumerate() {
            let next = idx
                .checked_sub(1)
                .and_then(|prev_idx| blocks.get(prev_idx))
                .map_or(old_head, |&(o, _)| o);
            let prev = blocks.get(idx + 1).map_or(u64::MAX, |&(o, _)| o);
            self.write_free_block_entry(off, size, prev, next)?;
        }
        self.update_prev_if_linked(old_head, first_off)?;
        self.allocator_strategy.set_ith_header_list(bucket, last_off);
        Ok(())
    }

    fn neighbors_look_free_in_mmap(
        mmap: &[u8],
        off: u64,
        len: u64,
        min_block: u64,
        bump_end: u64,
    ) -> bool {
        let edge_sz = DISK_EDGE_SIZE as u64;
        if off >= min_block
            && let Some(footer_off) = off.checked_sub(edge_sz)
            && let Ok(start) = usize::try_from(footer_off)
            && let Some(end) = start.checked_add(DISK_EDGE_SIZE)
            && let Some(slice) = mmap.get(start..end)
            && bytemuck::pod_read_unaligned::<DiskEdge>(slice).node == u64::MAX
        {
            return true;
        }
        if let Some(right_off) = off.checked_add(len)
            && right_off.saturating_add(edge_sz) <= bump_end
            && let Ok(start) = usize::try_from(right_off)
            && let Some(end) = start.checked_add(DISK_EDGE_SIZE)
            && let Some(slice) = mmap.get(start..end)
            && bytemuck::pod_read_unaligned::<DiskEdge>(slice).node == u64::MAX
        {
            return true;
        }
        false
    }

    fn zeroing_chunk(&mut self, start_offset: u64, end_offset: u64) -> Result<(), DbError> {
        if let Some(ref mut t) = self.tx {
            t.zero_mmap(self.file_id, start_offset, end_offset);
        } else {
            self.file_manager.zeroing_mmap(start_offset, end_offset)?;
        }
        Ok(())
    }

    /// Splits a remainder smallest-power-of-2 first and inserts each chunk into its bucket.
    fn split_capacity_into_power_of_2s(
        &mut self,
        new_offset: u64,
        new_cap: u64,
    ) -> Result<(), DbError> {
        let min_size = u64::from(self.get_min_size());
        let mut cap_div = new_cap >> min_size;
        let mut padding = 0;
        while cap_div != 0 {
            let index = u64::from(cap_div.trailing_zeros());
            let start_offset = new_offset + padding;
            let chunk_size = 1u64 << (index + min_size);

            self.push_free_block(start_offset, chunk_size)?;

            cap_div &= cap_div - 1;
            padding += chunk_size;
        }
        Ok(())
    }

    /// Pushes a coalesced extent by carving largest-power-of-2 blocks first.
    fn push_coalesced_extent(&mut self, mut offset: u64, mut remaining: u64) -> Result<(), DbError> {
        let min_block = self.min_block_size();
        while remaining >= min_block {
            let shift = (u64::BITS - 1) - remaining.leading_zeros();
            let chunk_size = (1u64 << shift).max(min_block);
            self.push_free_block(offset, chunk_size)?;
            offset += chunk_size;
            remaining -= chunk_size;
        }
        Ok(())
    }

    fn skip_cur(&mut self, prev_offset: u64, cur_offset: u64) -> Result<(), DbError> {
        let cur_disk_edge = self.read_disk_edge(cur_offset)?;
        let next_offset = cur_disk_edge.weight_offset;

        if prev_offset == u64::MAX {
            self.allocator_strategy
                .set_ith_header_list(self.get_number_link_list() - 1, next_offset);
        } else {
            let prev_disk_edge = self.read_disk_edge(prev_offset)?;
            let cap = prev_disk_edge.weight_len;
            let new_prev_disk_edge = DiskEdge::new(next_offset, cap, u64::MAX);
            self.write_disk_edges(prev_offset, prev_offset + cap, &new_prev_disk_edge)?;
        }

        self.update_prev_if_linked(next_offset, prev_offset)?;
        Ok(())
    }

    fn find_smallest_chunk(&self, size: u64) -> u64 {
        let mut index = self.find_index(&size);
        let limit = self.get_number_link_list();
        while index < limit {
            if self.allocator_strategy.get_ith_header_list(index) != u64::MAX {
                break;
            }
            index += 1;
        }
        index
    }

    fn insert_free_space(
        &mut self,
        new_cap: u64,
        new_offset: u64,
        _cur_disk_edge: &DiskEdge,
    ) -> Result<(), DbError> {
        if new_cap.is_power_of_two() {
            self.push_free_block(new_offset, new_cap)?;
        } else {
            self.split_capacity_into_power_of_2s(new_offset, new_cap)?;
        }
        Ok(())
    }

    fn find_free_space_big_enough(&mut self, size: u64) -> Result<u64, DbError> {
        let index = self.get_number_link_list() - 1;
        let mut offset = self.allocator_strategy.get_ith_header_list(index);
        let mut prev_offset = u64::MAX;

        while offset != u64::MAX {
            let disk_edge = self.read_disk_edge(offset)?;
            if disk_edge.weight_len >= size {
                self.skip_cur(prev_offset, offset)?;
                break;
            }
            prev_offset = offset;
            offset = disk_edge.weight_offset;
        }

        Ok(offset)
    }

    fn carve_chunk(&mut self, offset: u64, size: u64) -> Result<(), DbError> {
        let disk_edge = self.read_disk_edge(offset)?;
        let cap = disk_edge.weight_len;
        if cap < size {
            return Err(DbError::AllocatorError);
        }

        self.zeroing_chunk(offset, offset + size)?;
        if cap > size {
            let new_cap = cap - size;
            let new_offset = offset + size;
            self.insert_free_space(new_cap, new_offset, &disk_edge)?;
        }
        Ok(())
    }

    fn remove_head(&mut self, index: u64) -> Result<u64, DbError> {
        let offset = self.allocator_strategy.get_ith_header_list(index);
        let disk_edge = self.read_disk_edge(offset)?;
        let next_offset = disk_edge.weight_offset;
        self.allocator_strategy.set_ith_header_list(index, next_offset);
        self.update_prev_if_linked(next_offset, u64::MAX)?;
        Ok(offset)
    }

    fn try_verify_and_unlink(
        &mut self,
        cand_offset: u64,
        cand_size: u64,
        bump_end: u64,
        file_len: u64,
    ) -> Result<bool, DbError> {
        let min_block = self.min_block_size();
        if cand_size < min_block || !cand_size.is_power_of_two() {
            return Ok(false);
        }
        let Some(cand_end) = cand_offset.checked_add(cand_size) else {
            return Ok(false);
        };
        if cand_end > bump_end || cand_end > file_len {
            return Ok(false);
        }

        let (front, prev, magic) = self.read_link_header(cand_offset)?;
        if front.node != u64::MAX
            || front.weight_len != cand_size
            || magic != salted_magic(cand_offset, cand_size)
        {
            return Ok(false);
        }

        let back = self.read_disk_edge(cand_end - DISK_EDGE_SIZE as u64)?;
        if back.node != front.node
            || back.weight_len != front.weight_len
            || back.weight_offset != front.weight_offset
        {
            return Ok(false);
        }

        let bucket = self.find_index(&cand_size);
        let next = front.weight_offset;

        if prev == u64::MAX {
            if self.allocator_strategy.get_ith_header_list(bucket) != cand_offset {
                return Ok(false);
            }
            self.allocator_strategy.set_ith_header_list(bucket, next);
        } else {
            if prev >= cand_offset && prev < cand_end {
                return Ok(false);
            }
            if prev.saturating_add(LINK_HEADER_SIZE as u64) > file_len {
                return Ok(false);
            }
            let Ok((prev_front, _, prev_magic)) = self.read_link_header(prev) else {
                return Ok(false);
            };
            let prev_size = prev_front.weight_len;
            if prev_front.node != u64::MAX
                || prev_size < min_block
                || !prev_size.is_power_of_two()
                || prev_magic != salted_magic(prev, prev_size)
                || prev_front.weight_offset != cand_offset
            {
                return Ok(false);
            }
            let new_prev_edge = DiskEdge::new(next, prev_size, u64::MAX);
            self.write_disk_edges(prev, prev + prev_size, &new_prev_edge)?;
        }

        self.update_prev_if_linked(next, prev)?;
        self.zeroing_chunk(cand_offset, cand_offset + LINK_HEADER_SIZE as u64)?;
        self.zeroing_chunk(cand_end - DISK_EDGE_SIZE as u64, cand_end)?;
        Ok(true)
    }

    /// Allocates a block of at least `size` bytes from segregated free lists or bump tail.
    pub fn allocate_structure(&mut self, size: u64) -> Result<u64, DbError> {
        if size == 0 {
            return Err(DbError::AllocatorError);
        }
        let index = self.find_smallest_chunk(size);
        let overflow_bucket = self.get_number_link_list() - 1;
        if index < overflow_bucket {
            let offset = self.remove_head(index)?;
            self.carve_chunk(offset, size)?;
            return Ok(offset);
        }
        if index == overflow_bucket {
            let offset = self.find_free_space_big_enough(size)?;
            if offset != u64::MAX {
                self.carve_chunk(offset, size)?;
                return Ok(offset);
            }
        }
        Ok(self.allocator_strategy.bump_allocate(size))
    }

    /// Deallocates `[deallocate.offset, deallocate.offset + deallocate.capacity)` with O(1)
    /// bidirectional coalescing and automatic bump-pointer tail-trimming.
    pub fn deallocator(&mut self, deallocate: &Deallocate) -> Result<(), DbError> {
        let mut cur_offset = deallocate.offset;
        let mut cur_size = deallocate.capacity;
        if cur_offset == u64::MAX || cur_size == 0 {
            return Ok(());
        }

        let min_block = self.min_block_size();
        let file_len = self.file_manager.file_len()?;
        let bump_end = self.allocator_strategy.bump_end();

        let Some(dealloc_end) = cur_offset.checked_add(cur_size) else {
            return Err(DbError::AllocatorError);
        };
        if cur_offset >= bump_end || dealloc_end > bump_end {
            return Err(DbError::AllocatorError);
        }
        if cur_size >= min_block
            && cur_size.is_power_of_two()
            && cur_offset.saturating_add(LINK_HEADER_SIZE as u64) <= file_len
            && let Ok((front, _, magic)) = self.read_link_header(cur_offset)
            && front.node == u64::MAX
            && front.weight_len == cur_size
            && magic == salted_magic(cur_offset, cur_size)
        {
            return Err(DbError::AllocatorError);
        }

        // 1. Greedy left-coalescing
        while cur_offset >= min_block {
            let footer_off = cur_offset - DISK_EDGE_SIZE as u64;
            if footer_off + DISK_EDGE_SIZE as u64 > file_len {
                break;
            }
            let Ok(left_footer) = self.read_disk_edge(footer_off) else {
                break;
            };
            let left_size = left_footer.weight_len;
            if left_footer.node != u64::MAX
                || left_size < min_block
                || !left_size.is_power_of_two()
                || left_size > cur_offset
            {
                break;
            }
            let left_offset = cur_offset - left_size;
            if self.try_verify_and_unlink(left_offset, left_size, bump_end, file_len)? {
                cur_offset = left_offset;
                cur_size += left_size;
            } else {
                break;
            }
        }

        // 2. Greedy right-coalescing
        while let Some(right_offset) = cur_offset.checked_add(cur_size) {
            if right_offset.saturating_add(DISK_EDGE_SIZE as u64) > bump_end
                || right_offset.saturating_add(DISK_EDGE_SIZE as u64) > file_len
            {
                break;
            }
            let Ok(right_header) = self.read_disk_edge(right_offset) else {
                break;
            };
            let right_size = right_header.weight_len;
            if right_header.node != u64::MAX
                || right_size < min_block
                || !right_size.is_power_of_two()
            {
                break;
            }
            if self.try_verify_and_unlink(right_offset, right_size, bump_end, file_len)? {
                cur_size += right_size;
            } else {
                break;
            }
        }

        // 3. Atomic tail-trimming if coalesced block reaches bump_end
        if let Some(cur_end) = cur_offset.checked_add(cur_size)
            && cur_end == self.allocator_strategy.bump_end()
            && self.allocator_strategy.try_rewind_bump(cur_end, cur_offset)
        {
            if self.tx.is_some() || cur_end <= file_len {
                self.zeroing_chunk(cur_offset, cur_end)?;
            }
            return Ok(());
        }

        // 4. Push the coalesced free extent back into segregated buckets
        if cur_size.is_power_of_two() {
            self.push_free_block(cur_offset, cur_size)?;
        } else {
            self.push_coalesced_extent(cur_offset, cur_size)?;
        }
        Ok(())
    }

    /// Coalesces a batch of `(offset, capacity)` blocks in memory and frees each maximal
    /// contiguous run from highest offset downward so adjacent tail runs trim cleanly.
    ///
    /// # Errors
    /// Propagates any [`DbError`] returned while updating free-list tags or rewinding the bump tail.
    pub fn deallocate_batch(&mut self, freed: &mut [(u64, u64)]) -> Result<(), DbError> {
        if freed.is_empty() {
            return Ok(());
        }
        freed.sort_unstable_by_key(|&(off, _)| off);

        let mut runs: Vec<(u64, u64)> = Vec::with_capacity(freed.len().min(64));
        let mut cur_off = u64::MAX;
        let mut cur_len = 0u64;
        for &(off, len) in freed.iter() {
            if off == u64::MAX || len == 0 {
                continue;
            }
            if cur_off == u64::MAX {
                cur_off = off;
                cur_len = len;
            } else if cur_off.checked_add(cur_len) == Some(off) {
                cur_len += len;
            } else {
                runs.push((cur_off, cur_len));
                cur_off = off;
                cur_len = len;
            }
        }
        if cur_off != u64::MAX && cur_len > 0 {
            runs.push((cur_off, cur_len));
        }

        let mmap = self.file_manager.mmap_snapshot();
        let min_block = self.min_block_size();
        let mut pending_by_bucket: [Vec<(u64, u64)>; NUMBER_OF_BUCKETS] =
            std::array::from_fn(|_| Vec::new());

        for &(off, len) in runs.iter().rev() {
            let bump_end = self.allocator_strategy.bump_end();
            let can_defer = self.tx.as_ref().is_none_or(|t| !t.has_writes(self.file_id))
                && len >= min_block
                && len.is_power_of_two()
                && off.checked_add(len) != Some(bump_end)
                && !Self::neighbors_look_free_in_mmap(&mmap, off, len, min_block, bump_end);

            if can_defer
                && let Ok(bucket_idx) = usize::try_from(self.find_index(&len))
                && let Some(bucket_vec) = pending_by_bucket.get_mut(bucket_idx)
            {
                bucket_vec.push((off, len));
                continue;
            }

            self.flush_pending_chains(&mut pending_by_bucket)?;
            self.deallocator(&Deallocate::new(off, len))?;
        }
        self.flush_pending_chains(&mut pending_by_bucket)?;
        Ok(())
    }

    fn flush_pending_chains(
        &mut self,
        pending_by_bucket: &mut [Vec<(u64, u64)>; NUMBER_OF_BUCKETS],
    ) -> Result<(), DbError> {
        for (bucket_idx, blocks) in pending_by_bucket.iter_mut().enumerate() {
            if !blocks.is_empty() {
                self.push_free_chain(bucket_idx as u64, blocks)?;
                blocks.clear();
            }
        }
        Ok(())
    }
}

pub struct Deallocate {
    offset: u64,
    capacity: u64,
}

impl Deallocate {
    #[must_use]
    pub fn new(offset: u64, capacity: u64) -> Self {
        Self { offset, capacity }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::disk_storage::disk_edge::DiskEdge;
    use crate::storage::disk_storage::disk_node::DiskNode;
    use crate::storage::disk_storage::file_manager::FileManager;
    use crate::storage::disk_storage::super_block::SuperBlock;
    use std::sync::atomic::Ordering;

    /// Helper: create a `FileManager` backed by a temp file and a fresh `SuperBlock`.
    /// Returns `(FileManager, SuperBlock, TempDir)` — keep `TempDir` alive so the
    /// file isn't deleted while the mmap is still open.
    fn setup() -> (FileManager, SuperBlock, tempfile::TempDir) {
        let tmp = tempfile::tempdir().expect("failed to create temp dir");
        let path = tmp.path().join("test_structure.bin");
        let (fm, _) = FileManager::new(path).expect("failed to create FileManager");
        let sb = SuperBlock::new();
        (fm, sb, tmp)
    }

    /// Helper: write a free-block header (`DiskEdge` used as free-list node) at `offset`.
    /// `next` is the next pointer, `block_size` is the capacity of the free block.
    fn write_free_block(
        fm: &FileManager,
        offset: u64,
        next: u64,
        block_size: u64,
    ) -> Result<(), DbError> {
        let edge = DiskEdge::new(next, block_size, u64::MAX);
        let bytes = edge.convert_into_bytes();
        fm.writing_bytes_to_mmap(offset, offset + size_of::<DiskEdge>() as u64, bytes)?;
        // Write boundary tag at the end of the block
        fm.writing_bytes_to_mmap(
            offset + block_size - size_of::<DiskEdge>() as u64,
            offset + block_size,
            bytes,
        )?;
        Ok(())
    }

    /// Helper: read a `DiskEdge` from the mmap at the given offset.
    fn read_block(fm: &FileManager, offset: u64) -> Result<DiskEdge, DbError> {
        fm.reading_bytes(offset, offset + size_of::<DiskEdge>() as u64, |b: &[u8]| {
            bytemuck::pod_read_unaligned::<DiskEdge>(b)
        })
    }

    // ─────────────────────────────────────────────────────────────────────
    // find_index tests
    // ─────────────────────────────────────────────────────────────────────

    fn find_index_128_returns_bucket_0(all: &AllocatedStruct) {
        // 128 >> 7 = 1, leading_zeros(1) = 63, index = 63 - 63 = 0
        assert_eq!(all.find_index(&128), 0);
    }

    fn find_index_256_returns_bucket_1(all: &AllocatedStruct) {
        // 256 >> 7 = 2, leading_zeros(2) = 62, index = 63 - 62 = 1
        assert_eq!(all.find_index(&256), 1);
    }

    fn find_index_512_returns_bucket_2(all: &AllocatedStruct) {
        // 512 >> 7 = 4, leading_zeros(4) = 61, index = 63 - 61 = 2
        assert_eq!(all.find_index(&512), 2);
    }

    fn find_index_1024_returns_bucket_3(all: &AllocatedStruct) {
        assert_eq!(all.find_index(&1024), 3);
    }

    fn find_index_2048_returns_bucket_4(all: &AllocatedStruct) {
        assert_eq!(all.find_index(&2048), 4);
    }

    fn find_index_4096_returns_bucket_5(all: &AllocatedStruct) {
        assert_eq!(all.find_index(&4096), 5);
    }

    fn find_index_8192_returns_bucket_6(all: &AllocatedStruct) {
        // 8192 >> 7 = 64, leading_zeros(64) = 57, index = 63 - 57 = 6
        assert_eq!(all.find_index(&8192), 6);
    }

    // ─────────────────────────────────────────────────────────────────────
    // allocate_structure: exact-fit from correct bucket
    // ─────────────────────────────────────────────────────────────────────

    #[test]
    fn allocate_exact_fit_returns_block_and_advances_list() {
        let (mut fm, sb, _tmp) = setup();

        // Place a 128-byte free block at offset 0, next = u64::MAX (end of list)
        write_free_block(&mut fm, 0, u64::MAX, 128).unwrap();
        sb.next_header_structure(&0, &0); // bucket 0 head -> offset 0

        let mut alloc = AllocatedStruct::new(&mut fm, &sb, None, FileId::Structure);

        let offset = alloc.allocate_structure(128).unwrap();

        find_index_128_returns_bucket_0(&alloc);
        find_index_256_returns_bucket_1(&alloc);
        find_index_512_returns_bucket_2(&alloc);
        find_index_1024_returns_bucket_3(&alloc);
        find_index_2048_returns_bucket_4(&alloc);
        find_index_4096_returns_bucket_5(&alloc);
        find_index_8192_returns_bucket_6(&alloc);

        assert_eq!(offset, 0);
        // Bucket 0 should now be empty (u64::MAX)
        assert_eq!(sb.get_ith_header_structure(0), u64::MAX);
    }

    #[test]
    fn allocate_exact_fit_chains_to_next() {
        let (mut fm, sb, _tmp) = setup();

        // Two 128-byte free blocks: [0] -> [256] -> u64::MAX
        write_free_block(&mut fm, 256, u64::MAX, 128).unwrap();
        write_free_block(&mut fm, 0, 256, 128).unwrap();
        sb.next_header_structure(&0, &0);

        let mut alloc = AllocatedStruct::new(&mut fm, &sb, None, FileId::Structure);

        let offset = alloc.allocate_structure(128).unwrap();
        assert_eq!(offset, 0);
        // Bucket 0 head should now point to the second block
        assert_eq!(sb.get_ith_header_structure(0), 256);
    }

    #[test]
    fn allocate_zeroes_returned_region() {
        let (mut fm, sb, _tmp) = setup();

        // Fill offset 0..128 with non-zero data, then place a free block header there
        fm.writing_bytes_to_mmap(0, 128, &[0xFF; 128]).unwrap();
        write_free_block(&mut fm, 0, u64::MAX, 128).unwrap();
        sb.next_header_structure(&0, &0);

        let mut alloc = AllocatedStruct::new(&mut fm, &sb, None, FileId::Structure);

        let offset = alloc.allocate_structure(128).unwrap();
        assert_eq!(offset, 0);

        // The returned region should be zeroed
        let data = fm.reading_bytes(0, 128, <[u8]>::to_vec).unwrap();
        assert!(
            data.iter().all(|&b| b == 0),
            "allocated region should be zeroed"
        );
    }

    // ─────────────────────────────────────────────────────────────────────
    // allocate_structure: splitting with power-of-2 remainder
    // ─────────────────────────────────────────────────────────────────────

    #[test]
    fn allocate_splits_power_of_2_remainder() {
        let (mut fm, sb, _tmp) = setup();

        // Place a 256-byte free block at offset 0, in bucket 1
        write_free_block(&mut fm, 0, u64::MAX, 256).unwrap();
        sb.next_header_structure(&1, &0);

        let mut alloc = AllocatedStruct::new(&mut fm, &sb, None, FileId::Structure);

        // Request 128 bytes from bucket 1 (256-byte block)
        let offset = alloc.allocate_structure(128).unwrap();
        assert_eq!(offset, 0);

        // Remainder is 128 bytes (power of 2) → should go into bucket 0
        let remainder_offset = 128u64;
        assert_eq!(sb.get_ith_header_structure(0), remainder_offset);

        // The remainder block should have correct metadata
        let remainder = read_block(&fm, remainder_offset).unwrap();
        assert_eq!(remainder.weight_len, 128);
    }

    #[test]
    fn allocate_splits_non_power_of_2_remainder() {
        let (mut fm, sb, _tmp) = setup();

        // Place a 512-byte free block at offset 0, in bucket 2
        // Request 128 bytes → remainder = 384 = 256 + 128 (non-power-of-2)
        write_free_block(&mut fm, 0, u64::MAX, 512).unwrap();
        sb.next_header_structure(&2, &0);

        let mut alloc = AllocatedStruct::new(&mut fm, &sb, None, FileId::Structure);

        let offset = alloc.allocate_structure(128).unwrap();
        assert_eq!(offset, 0);

        // Remainder of 384 bytes should be split into:
        // - 128 bytes (bucket 0) at offset 128
        // - 256 bytes (bucket 1) at offset 256
        // Both buckets should have entries
        assert_ne!(
            sb.get_ith_header_structure(0),
            u64::MAX,
            "bucket 0 should have the 128-byte piece"
        );
        assert_ne!(
            sb.get_ith_header_structure(1),
            u64::MAX,
            "bucket 1 should have the 256-byte piece"
        );
    }

    // ─────────────────────────────────────────────────────────────────────
    // allocate_structure: promotion to higher bucket
    // ─────────────────────────────────────────────────────────────────────

    #[test]
    fn allocate_promotes_to_higher_bucket_when_target_empty() {
        let (mut fm, sb, _tmp) = setup();

        // Bucket 0 is empty, bucket 1 has a 256-byte block
        write_free_block(&mut fm, 0, u64::MAX, 256).unwrap();
        sb.next_header_structure(&1, &0);
        // bucket 0 stays at u64::MAX (empty)

        let mut alloc = AllocatedStruct::new(&mut fm, &sb, None, FileId::Structure);

        // Request 128 bytes — bucket 0 is empty, should promote to bucket 1
        let offset = alloc.allocate_structure(128).unwrap();
        assert_eq!(offset, 0);

        // Remainder (128 bytes) should be in bucket 0
        assert_ne!(sb.get_ith_header_structure(0), u64::MAX);
    }

    // ─────────────────────────────────────────────────────────────────────
    // allocate_structure: overflow bucket (bucket 6)
    // ─────────────────────────────────────────────────────────────────────

    #[test]
    fn allocate_from_overflow_bucket_exact_fit() {
        let (mut fm, sb, _tmp) = setup();

        let block_size: u64 = 16384; // 16KB, goes into bucket 6
        // Place a single block in bucket 6
        write_free_block(&mut fm, 0, u64::MAX, block_size).unwrap();
        sb.next_header_structure(&6, &0);

        let mut alloc = AllocatedStruct::new(&mut fm, &sb, None, FileId::Structure);

        let offset = alloc.allocate_structure(block_size).unwrap();
        assert_eq!(offset, 0);
        // Bucket 6 should now be empty
        assert_eq!(sb.get_ith_header_structure(6), u64::MAX);
    }

    #[test]
    fn allocate_from_overflow_bucket_with_split() {
        let (mut fm, sb, _tmp) = setup();

        let block_size: u64 = 16384; // 16KB
        let request_size: u64 = 8192; // 8KB
        write_free_block(&mut fm, 0, u64::MAX, block_size).unwrap();
        sb.next_header_structure(&6, &0);

        let mut alloc = AllocatedStruct::new(&mut fm, &sb, None, FileId::Structure);

        let offset = alloc.allocate_structure(request_size).unwrap();
        assert_eq!(offset, 0);

        // Remainder of 8192 bytes should be split and placed into a bucket
        // 8192 >> 7 = 64, index = 6 → bucket 6
        assert_ne!(
            sb.get_ith_header_structure(6),
            u64::MAX,
            "remainder should be in bucket 6"
        );
    }

    #[test]
    fn allocate_overflow_bucket_skips_too_small_blocks() {
        let (mut fm, sb, _tmp) = setup();

        // Two blocks in bucket 6:
        // Block at offset 0: 8192 bytes (too small for our request)
        // Block at offset 16384: 32768 bytes (large enough)
        write_free_block(&mut fm, 16384, u64::MAX, 32768).unwrap();
        write_free_block(&mut fm, 0, 16384, 8192).unwrap();
        sb.next_header_structure(&6, &0);

        let mut alloc = AllocatedStruct::new(&mut fm, &sb, None, FileId::Structure);

        // Request 16384 bytes — first block (8192) is too small, should skip to second
        let offset = alloc.allocate_structure(16384).unwrap();
        assert_eq!(offset, 16384);
    }

    // ─────────────────────────────────────────────────────────────────────
    // allocate_structure: fallback to bump allocation
    // ─────────────────────────────────────────────────────────────────────

    #[test]
    fn allocate_falls_back_to_bump_when_all_buckets_empty() {
        let (mut fm, sb, _tmp) = setup();
        // All buckets are empty (default SuperBlock has u64::MAX in all headers)
        // next_structure_free_block starts at 0

        let offset = {
            let mut alloc = AllocatedStruct::new(&mut fm, &sb, None, FileId::Structure);
            alloc.allocate_structure(256).unwrap()
        };
        assert_eq!(offset, 0); // bump starts at 0
        assert_eq!(sb.next_structure_free_block.load(Ordering::Acquire), 256); // advanced by size

        let offset2 = {
            let mut alloc = AllocatedStruct::new(&mut fm, &sb, None, FileId::Structure);
            alloc.allocate_structure(128).unwrap()
        };
        assert_eq!(offset2, 256); // next bump
        assert_eq!(sb.next_structure_free_block.load(Ordering::Acquire), 384);
    }

    #[test]
    fn allocate_falls_back_when_overflow_bucket_has_no_fit() {
        let (mut fm, sb, _tmp) = setup();

        // Only bucket 6 has a block, but it's too small
        write_free_block(&mut fm, 0, u64::MAX, 8192).unwrap();
        sb.next_header_structure(&6, &0);

        let mut alloc = AllocatedStruct::new(&mut fm, &sb, None, FileId::Structure);

        // Request 32768 — only block in bucket 6 is 8192, too small
        let offset = alloc.allocate_structure(32768).unwrap();
        // Should fall back to bump allocation
        assert_eq!(offset, 0);
        assert_eq!(sb.next_structure_free_block.load(Ordering::Acquire), 32768);
    }

    // ─────────────────────────────────────────────────────────────────────
    // allocate_structure: multiple sequential allocations
    // ─────────────────────────────────────────────────────────────────────

    #[test]
    fn multiple_allocations_from_same_bucket() {
        let (mut fm, sb, _tmp) = setup();

        // Three 128-byte free blocks chained: 0 -> 256 -> 512 -> u64::MAX
        write_free_block(&mut fm, 512, u64::MAX, 128).unwrap();
        write_free_block(&mut fm, 256, 512, 128).unwrap();
        write_free_block(&mut fm, 0, 256, 128).unwrap();
        sb.next_header_structure(&0, &0);

        let mut alloc = AllocatedStruct::new(&mut fm, &sb, None, FileId::Structure);

        let o1 = alloc.allocate_structure(128).unwrap();
        let o2 = alloc.allocate_structure(128).unwrap();
        let o3 = alloc.allocate_structure(128).unwrap();

        assert_eq!(o1, 0);
        assert_eq!(o2, 256);
        assert_eq!(o3, 512);

        // All consumed, bucket should be empty
        assert_eq!(sb.get_ith_header_structure(0), u64::MAX);
    }

    #[test]
    fn allocate_returns_non_overlapping_regions() {
        let (mut fm, sb, _tmp) = setup();

        // Use bump allocation to test non-overlap
        let mut alloc = AllocatedStruct::new(&mut fm, &sb, None, FileId::Structure);

        let o1 = alloc.allocate_structure(256).unwrap();
        let o2 = alloc.allocate_structure(512).unwrap();
        let o3 = alloc.allocate_structure(128).unwrap();

        // Regions must not overlap
        assert!(o1 + 256 <= o2, "region 1 overlaps region 2");
        assert!(o2 + 512 <= o3, "region 2 overlaps region 3");
    }

    // ─────────────────────────────────────────────────────────────────────
    // Implicit Invariant Tests (Doubling Sizes)
    // ─────────────────────────────────────────────────────────────────────
    #[test]
    fn test_strict_doubling_invariant() {
        let (mut fm, sb, _tmp) = setup();
        let mut alloc = AllocatedStruct::new(&mut fm, &sb, None, FileId::Structure);

        // We simulate the database behavior where sizes strictly double:
        // 128, 256, 512, 1024, 2048, 4096
        let sizes = [128, 256, 512, 1024, 2048, 4096];
        let mut nodes = Vec::new();

        // 1. Allocate all doubling sizes (uses bump allocator since free lists are empty)
        for &size in &sizes {
            let offset = alloc.allocate_structure(size).unwrap();
            let mut node = DiskNode::new(offset, 0, 0);
            node.capacity = size;
            node.list_edges_offset = offset;
            nodes.push(node);
        }

        // 2. Deallocate them in reverse order
        for node in nodes.iter().rev() {
            let deallocate = Deallocate::new(node.list_edges_offset, node.capacity);
            alloc.deallocator(&deallocate).unwrap();
        }

        // 3. Re-allocate the same sizes. They should succeed without panics or underflows.
        for &size in &sizes {
            let offset = alloc.allocate_structure(size).unwrap();
            let _expected_bucket = alloc.find_index(&size);
            assert_ne!(offset, u64::MAX);
        }
    }
}
