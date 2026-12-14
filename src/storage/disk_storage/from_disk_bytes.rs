/// Trait for deserializing a type from a raw byte slice read from disk.
///
/// Implementors convert a `&[u8]` into an **owned** value of `Self`.
pub trait FromDiskBytes {
    /// Constructs an **owned** instance from the given byte slice.
    ///
    /// `bytes` is needed to provide the raw disk data to deserialize from.
    ///
    /// # Panics
    /// May panic if the byte slice length does not match the expected size
    /// for the target type.
    fn from_bytes(bytes: &[u8]) -> Self;
}

/// `FromDiskBytes` implementation for `String`.
///
/// Interprets the byte slice as UTF-8 and returns an **owned** `String`.
///
/// `bytes` is needed to provide the raw UTF-8 disk data to deserialize from.
///
/// # Panics
/// Panics if the bytes are not valid UTF-8.
impl FromDiskBytes for String {
    fn from_bytes(bytes: &[u8]) -> Self {
        std::str::from_utf8(bytes)
            .expect("Fatal: Corrupted disk read! Invalid UTF-8 in String weight/key")
            .to_string()
    }
}

macro_rules! impl_from_disk_bytes_numeric {
    ($($t:ty),*) => {
        $(
            impl FromDiskBytes for $t {
                /// Deserializes a numeric type from disk bytes.
                ///
                /// `bytes` is needed to provide the raw disk data to deserialize from.
                ///
                /// # Panics
                /// Panics if the byte slice length does not match the expected size.
                fn from_bytes(bytes: &[u8]) -> Self {
                    let arr = bytes
                        .try_into()
                        .expect("Fatal: Corrupted disk read! Byte slice length mismatch!");
                    <$t>::from_le_bytes(arr)
                }
            }
        )*
    };
}

impl_from_disk_bytes_numeric!(
    u8, u16, u32, u64, u128,
    i8, i16, i32, i64, i128,
    f32, f64
);

pub trait AsDiskBytes {
    fn as_disk_bytes(&self) -> Vec<u8>;

    /// Borrows or stack-encodes the serialized byte representation of `self`
    /// without heap allocation when possible.
    fn with_disk_bytes<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        let bytes = self.as_disk_bytes();
        f(&bytes)
    }
}

impl AsDiskBytes for String {
    fn as_disk_bytes(&self) -> Vec<u8> {
        self.as_bytes().to_vec()
    }

    #[inline]
    fn with_disk_bytes<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        f(self.as_bytes())
    }
}

macro_rules! impl_as_disk_bytes_numeric {
    ($($t:ty),*) => {
        $(
            impl AsDiskBytes for $t {
                fn as_disk_bytes(&self) -> Vec<u8> {
                    self.to_le_bytes().to_vec()
                }

                #[inline]
                fn with_disk_bytes<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
                    let arr = self.to_le_bytes();
                    f(&arr)
                }
            }
        )*
    };
}

impl_as_disk_bytes_numeric!(
    u8, u16, u32, u64, u128,
    i8, i16, i32, i64, i128,
    f32, f64
);
