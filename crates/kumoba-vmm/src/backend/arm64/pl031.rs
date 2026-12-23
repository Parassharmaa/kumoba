//! Minimal ARM `PrimeCell` PL031 RTC (`0x0901_0000`) for ARM64 wall-clock boot
//! and snapshot/restore.

use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

const RTCDR: u64 = 0x000;
const RTCMR: u64 = 0x004;
const RTCLR: u64 = 0x008;
const RTCCR: u64 = 0x00c;
const RTCIMSC: u64 = 0x010;
const RTCRIS: u64 = 0x014;
const RTCMIS: u64 = 0x018;
const RTCICR: u64 = 0x01c;

const PERIPH_ID: [u32; 8] = [0x31, 0x10, 0x14, 0x00, 0x0d, 0xf0, 0x05, 0xb1];

/// Serializable PL031 RTC state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pl031Snapshot {
    /// Guest-written load register offset relative to host Unix epoch.
    pub offset_secs: i64,
    /// Match register.
    pub mr: u32,
    /// Last written load register.
    pub lr: u32,
    /// Interrupt mask register.
    pub imsc: u32,
    /// Raw interrupt status.
    pub ris: u32,
}

/// ARM `PrimeCell` PL031 real-time clock.
pub struct Pl031Rtc {
    state: Pl031Snapshot,
}

impl Pl031Rtc {
    /// Creates a new PL031 RTC initialized to current host UTC time.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Pl031Snapshot::default(),
        }
    }

    /// Captures PL031 register state.
    #[must_use]
    pub fn snapshot(&self) -> Pl031Snapshot {
        self.state
    }

    /// Restores PL031 register state from a snapshot.
    pub fn restore(&mut self, snap: Pl031Snapshot) {
        self.state = snap;
    }

    fn host_secs() -> i64 {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        i64::try_from(secs).unwrap_or(0)
    }

    fn current_rtc_secs(&self) -> u32 {
        let total = Self::host_secs().saturating_add(self.state.offset_secs);
        u32::try_from(total.max(0)).unwrap_or(u32::MAX)
    }

    /// Handles an MMIO read inside the 4 KiB PL031 window.
    pub fn read(&self, offset: u64, data: &mut [u8]) {
        let val: u32 = match offset {
            RTCDR => self.current_rtc_secs(),
            RTCMR => self.state.mr,
            RTCLR => self.state.lr,
            RTCCR => 1, // RTC enabled
            RTCIMSC => self.state.imsc,
            RTCRIS => self.state.ris,
            RTCMIS => self.state.ris & self.state.imsc,
            0xfe0..=0xffc if offset.is_multiple_of(4) => {
                let idx = usize::try_from((offset - 0xfe0) / 4).unwrap_or(0);
                PERIPH_ID.get(idx).copied().unwrap_or(0)
            }
            _ => 0,
        };
        let bytes = val.to_le_bytes();
        let n = data.len().min(bytes.len());
        data[..n].copy_from_slice(&bytes[..n]);
        data[n..].fill(0);
    }

    /// Handles an MMIO write inside the 4 KiB PL031 window.
    pub fn write(&mut self, offset: u64, data: &[u8]) {
        let mut buf = [0u8; 4];
        let n = data.len().min(4);
        buf[..n].copy_from_slice(&data[..n]);
        let val = u32::from_le_bytes(buf);

        match offset {
            RTCMR => self.state.mr = val,
            RTCLR => {
                self.state.lr = val;
                self.state.offset_secs = i64::from(val).saturating_sub(Self::host_secs());
            }
            RTCIMSC => self.state.imsc = val & 1,
            RTCICR => self.state.ris &= !(val & 1),
            _ => {}
        }
    }
}

impl Default for Pl031Rtc {
    fn default() -> Self {
        Self::new()
    }
}
