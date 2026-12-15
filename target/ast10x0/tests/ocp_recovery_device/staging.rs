// Licensed under the Apache-2.0 license
// SPDX-License-Identifier: Apache-2.0

//! [`SliceStaging`], the [`FifoSink`] over the staging region that the board
//! configuration names.

use openprot_ocp_recovery_server::{FifoSink, StagingError};

/// Stages the image in a region the board hands over, with the bookkeeping of
/// `RamStaging`. `RamStaging` holds an array of its capacity by value, and the
/// kernel stack of this image cannot hold the array.
pub struct SliceStaging {
    region: &'static mut [u8],
    /// The bytes staged so far, at most the announced size.
    len: usize,
    /// The image size from `INDIRECT_FIFO_CTRL`, or `None` before the first
    /// `begin_image`.
    announced: Option<u64>,
}

impl SliceStaging {
    /// Stages into `region`, with no image announced.
    pub fn new(region: &'static mut [u8]) -> Self {
        Self {
            region,
            len: 0,
            announced: None,
        }
    }

    /// The bytes staged since the last `begin_image`.
    pub fn staged(&self) -> &[u8] {
        self.region.get(..self.len).unwrap_or(&[])
    }
}

impl FifoSink for SliceStaging {
    fn begin_image(&mut self, size_bytes: u64) -> Result<(), StagingError> {
        if size_bytes > self.region.len() as u64 {
            return Err(StagingError::ImageTooLarge);
        }
        self.len = 0;
        self.announced = Some(size_bytes);
        Ok(())
    }

    fn append(&mut self, bytes: &[u8]) -> Result<(), StagingError> {
        let announced = self.announced.ok_or(StagingError::NoImageAnnounced)?;
        let end = self
            .len
            .checked_add(bytes.len())
            .ok_or(StagingError::PastAnnouncedSize)?;
        if end as u64 > announced {
            return Err(StagingError::PastAnnouncedSize);
        }
        // `begin_image` bounds `announced` by the region length, so the range
        // lies inside the region.
        let dst = self
            .region
            .get_mut(self.len..end)
            .ok_or(StagingError::PastAnnouncedSize)?;
        dst.copy_from_slice(bytes);
        self.len = end;
        Ok(())
    }
}
