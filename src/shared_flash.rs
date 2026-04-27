use core::cell::RefCell;
use core::ops::{Deref, DerefMut};
use critical_section::Mutex;
use embedded_storage::{
    ReadStorage, Storage,
    nor_flash::{ErrorType, MultiwriteNorFlash, NorFlash, ReadNorFlash},
};

/// Shared flash owner used by [`SharedFlash`].
pub struct SharedFlashMutex<F> {
    inner: Mutex<RefCell<F>>,
}

impl<'d> SharedFlashMutex<esp_storage::FlashStorage<'d>> {
    /// Create a new shared flash owner from the ESP flash peripheral.
    pub fn new(flash: esp_hal::peripherals::FLASH<'d>) -> Self {
        let storage = esp_storage::FlashStorage::new(flash);
        Self {
            inner: Mutex::new(RefCell::new(storage)),
        }
    }
}

impl<F> Deref for SharedFlashMutex<F> {
    type Target = Mutex<RefCell<F>>;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
impl<F> DerefMut for SharedFlashMutex<F> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

/// A shared flash handle backed by a critical-section mutex.
///
/// Each storage operation locks the underlying flash for the duration of the
/// trait call. This solves aliasing, but it still serializes flash access.
#[derive(Clone, Copy)]
pub struct SharedFlash<'a, F> {
    inner: &'a Mutex<RefCell<F>>,
}

impl<'a, F> SharedFlash<'a, F> {
    /// Create a new shared flash handle from a mutex-protected flash backend.
    pub const fn new(inner: &'a Mutex<RefCell<F>>) -> Self {
        Self { inner }
    }

    fn with_ref<R>(&self, f: impl FnOnce(&F) -> R) -> R {
        critical_section::with(|cs| {
            let flash = self.inner.borrow_ref(cs);
            f(&flash)
        })
    }

    fn with_mut<R>(&self, f: impl FnOnce(&mut F) -> R) -> R {
        critical_section::with(|cs| {
            let mut flash = self.inner.borrow_ref_mut(cs);
            f(&mut flash)
        })
    }
}

impl<F> ReadStorage for SharedFlash<'_, F>
where
    F: ReadStorage,
{
    type Error = F::Error;

    fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        self.with_mut(|flash| flash.read(offset, bytes))
    }

    fn capacity(&self) -> usize {
        self.with_ref(ReadStorage::capacity)
    }
}

impl<F> Storage for SharedFlash<'_, F>
where
    F: Storage,
{
    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        self.with_mut(|flash| flash.write(offset, bytes))
    }
}

impl<F> ErrorType for SharedFlash<'_, F>
where
    F: ErrorType,
{
    type Error = F::Error;
}

impl<F> ReadNorFlash for SharedFlash<'_, F>
where
    F: ReadNorFlash,
{
    const READ_SIZE: usize = F::READ_SIZE;

    fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        self.with_mut(|flash| flash.read(offset, bytes))
    }

    fn capacity(&self) -> usize {
        self.with_ref(ReadNorFlash::capacity)
    }
}

impl<F> NorFlash for SharedFlash<'_, F>
where
    F: NorFlash,
{
    const WRITE_SIZE: usize = F::WRITE_SIZE;
    const ERASE_SIZE: usize = F::ERASE_SIZE;

    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        self.with_mut(|flash| flash.write(offset, bytes))
    }

    fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
        self.with_mut(|flash| flash.erase(from, to))
    }
}

impl<F> MultiwriteNorFlash for SharedFlash<'_, F> where F: MultiwriteNorFlash {}
