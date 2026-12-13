use crate::core::db_error::DbError;

#[inline(always)]
pub(crate) fn offset_to_usize(offset: u64) -> Result<usize, DbError> {
    usize::try_from(offset).map_err(|_| DbError::CorruptOffset{offset})
}

