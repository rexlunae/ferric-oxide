use core::cell::UnsafeCell;
use core::fmt::Debug;
use core::marker::PhantomData;

use common::io::{Io, MmioPtr};

/// A value that can be stored in a virtio PCI register.
///
/// `Repr` must have the same size and alignment as `Self`. Unsigned integers satisfy this
/// directly; a bitflags wrapper can implement it with its underlying integer type.
pub trait MmioRegister: Copy {
    /// The unsigned integer with the register's width and layout.
    type Repr: MmioRepr;

    /// Returns the representation written to the device.
    fn into_repr(self) -> Self::Repr;

    /// Rebuilds the value from the representation read from the device.
    fn from_repr(repr: Self::Repr) -> Self;
}

/// The unsigned integer representation of an [`MmioRegister`].
pub trait MmioRepr: Copy {
    /// Reads a register value from `ptr`.
    ///
    /// # Safety
    ///
    /// `ptr` must point to aligned device memory valid for a read of `Self`.
    unsafe fn read_mmio(ptr: *const Self) -> Self;

    /// Writes `value` to the register at `ptr`.
    ///
    /// # Safety
    ///
    /// `ptr` must point to aligned device memory valid for a write of `Self`.
    unsafe fn write_mmio(ptr: *mut Self, value: Self);
}

macro_rules! impl_mmio_repr {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl MmioRepr for $ty {
                #[inline]
                unsafe fn read_mmio(ptr: *const Self) -> Self {
                    // SAFETY: the caller guarantees `ptr` is valid and aligned.
                    unsafe { MmioPtr::new(ptr.cast_mut()) }.read()
                }

                #[inline]
                unsafe fn write_mmio(ptr: *mut Self, value: Self) {
                    // SAFETY: the caller guarantees `ptr` is valid and aligned.
                    let mut register = unsafe { MmioPtr::new(ptr) };
                    register.write(value);
                }
            }

            impl MmioRegister for $ty {
                type Repr = $ty;

                #[inline]
                fn into_repr(self) -> Self::Repr {
                    self
                }

                #[inline]
                fn from_repr(repr: Self::Repr) -> Self {
                    repr
                }
            }
        )+
    };
}

impl_mmio_repr!(u8, u16, u32, u64);

/// A typed MMIO register in a device BAR.
///
/// Unlike [`VolatileCell`], which serves plain volatile accesses to DMA memory, this cell
/// routes every access through [`common::io::MmioPtr`]. On aarch64 that emits a single
/// syndrome-carrying `ldr`/`str`, which KVM and QEMU's HVF backend need to emulate the trap.
#[repr(transparent)]
pub struct MmioCell<T> {
    value: UnsafeCell<T>,
}

impl<T: MmioRegister> MmioCell<T> {
    /// Creates a cell containing `value`.
    #[inline]
    pub const fn new(value: T) -> Self {
        Self {
            value: UnsafeCell::new(value),
        }
    }

    /// Returns a copy of the register value.
    #[inline]
    pub fn get(&self) -> T {
        // SAFETY: `value` holds a `T`, and `Repr` has the same size and alignment.
        let repr = unsafe { T::Repr::read_mmio(self.value.get().cast::<T::Repr>()) };
        T::from_repr(repr)
    }

    /// Writes `value` to the register.
    #[inline]
    pub fn set(&mut self, value: T) {
        // SAFETY: as for `get`.
        unsafe { T::Repr::write_mmio(self.value.get().cast::<T::Repr>(), value.into_repr()) };
    }
}

impl<T> Debug for MmioCell<T>
where
    T: Debug + MmioRegister,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MmioCell")
            .field("value", &self.get())
            .finish()
    }
}

// SAFETY: accesses to the wrapped register go through `MmioCell`'s volatile MMIO accessors.
unsafe impl<T> Sync for MmioCell<T> {}

#[repr(C)]
pub struct VolatileCell<T> {
    value: UnsafeCell<T>,
}

impl<T: Copy> VolatileCell<T> {
    #[inline]
    pub const fn new(value: T) -> Self {
        Self {
            value: UnsafeCell::new(value),
        }
    }

    /// Returns a copy of the contained value.
    #[inline]
    pub fn get(&self) -> T {
        unsafe { core::ptr::read_volatile(self.value.get()) }
    }

    /// Sets the contained value.
    #[inline]
    pub fn set(&mut self, value: T) {
        unsafe { core::ptr::write_volatile(self.value.get(), value) }
    }
}

impl<T> Debug for VolatileCell<T>
where
    T: Debug + Copy,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VolatileCell")
            .field("value", &self.get())
            .finish()
    }
}

unsafe impl<T> Sync for VolatileCell<T> {}

#[repr(C)]
pub struct IncompleteArrayField<T>(PhantomData<T>, [T; 0]);

impl<T> Default for IncompleteArrayField<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> IncompleteArrayField<T> {
    #[inline]
    pub const fn new() -> Self {
        IncompleteArrayField(PhantomData, [])
    }

    /// Returns the field as a slice of `len` elements.
    ///
    /// # Safety
    ///
    /// The field must be followed by at least `len` initialized `T` elements.
    #[inline]
    pub unsafe fn as_slice(&self, len: usize) -> &[T] {
        core::slice::from_raw_parts(self.as_ptr(), len)
    }

    /// Returns the field as a mutable slice of `len` elements.
    ///
    /// # Safety
    ///
    /// The field must be followed by at least `len` initialized `T` elements, and no other
    /// reference may alias them.
    #[inline]
    pub unsafe fn as_mut_slice(&mut self, len: usize) -> &mut [T] {
        core::slice::from_raw_parts_mut(self.as_mut_ptr(), len)
    }

    /// Returns a pointer to the first element of the field.
    ///
    /// # Safety
    ///
    /// The pointer is only valid for reads within the enclosing allocation.
    #[inline]
    pub unsafe fn as_ptr(&self) -> *const T {
        self as *const _ as *const T
    }

    /// Returns a mutable pointer to the first element of the field.
    ///
    /// # Safety
    ///
    /// The pointer is only valid for writes within the enclosing allocation, and no other
    /// reference may alias them.
    #[inline]
    pub unsafe fn as_mut_ptr(&mut self) -> *mut T {
        self as *mut _ as *mut T
    }
}

pub const fn align(val: usize, align: usize) -> usize {
    (val + align) & !align
}

#[cfg(test)]
mod tests {
    use super::{MmioCell, MmioRegister, VolatileCell};
    use crate::spec::DeviceStatusFlags;

    #[test]
    fn mmio_cell_round_trips_every_width() {
        let mut byte = MmioCell::new(0u8);
        byte.set(0xa5);
        assert_eq!(byte.get(), 0xa5);

        let mut half = MmioCell::new(0u16);
        half.set(0xbeef);
        assert_eq!(half.get(), 0xbeef);

        let mut word = MmioCell::new(0u32);
        word.set(0xdead_beef);
        assert_eq!(word.get(), 0xdead_beef);

        let mut double = MmioCell::new(0u64);
        double.set(0x0123_4567_89ab_cdef);
        assert_eq!(double.get(), 0x0123_4567_89ab_cdef);
    }

    #[test]
    fn bitflags_round_trip_through_the_integer_repr() {
        let flags = DeviceStatusFlags::ACKNOWLEDGE
            | DeviceStatusFlags::DRIVER
            | DeviceStatusFlags::FEATURES_OK;
        assert_eq!(flags.into_repr(), flags.bits());
        assert_eq!(DeviceStatusFlags::from_repr(flags.bits()), flags);

        let mut cell = MmioCell::new(DeviceStatusFlags::empty());
        cell.set(flags);
        assert_eq!(cell.get(), flags);
    }

    #[test]
    fn mmio_cell_preserves_the_register_layout() {
        assert_eq!(size_of::<MmioCell<u8>>(), size_of::<u8>());
        assert_eq!(size_of::<MmioCell<u16>>(), size_of::<u16>());
        assert_eq!(size_of::<MmioCell<u32>>(), size_of::<u32>());
        assert_eq!(size_of::<MmioCell<u64>>(), size_of::<u64>());
        assert_eq!(align_of::<MmioCell<u32>>(), align_of::<u32>());
        assert_eq!(
            size_of::<MmioCell<DeviceStatusFlags>>(),
            size_of::<DeviceStatusFlags>()
        );
    }

    #[test]
    fn volatile_cell_still_round_trips() {
        let mut cell = VolatileCell::new(0u32);
        cell.set(0x1234_5678);
        assert_eq!(cell.get(), 0x1234_5678);
    }
}
