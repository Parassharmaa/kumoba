//! Minimal ARM `PrimeCell` PL011 UART (`0x0900_0000`) for early ARM64 kernel
//! console output and snapshot/restore.

use serde::{Deserialize, Serialize};
use std::{
    io::Write,
    sync::{Arc, Mutex},
};

const UARTDR: u64 = 0x000;
const UARTFR: u64 = 0x018;
const UARTIBRD: u64 = 0x024;
const UARTFBRD: u64 = 0x028;
const UARTLCR_H: u64 = 0x02c;
const UARTCR: u64 = 0x030;
const UARTIFLS: u64 = 0x034;
const UARTIMSC: u64 = 0x038;
const UARTRIS: u64 = 0x03c;
const UARTMIS: u64 = 0x040;
const UARTICR: u64 = 0x044;

const UARTFR_TXFE: u32 = 1 << 7;
const UARTFR_RXFE: u32 = 1 << 4;

// Standard ARM PL011 PrimeCell peripheral and component IDs.
const PERIPH_ID: [u32; 8] = [0x11, 0x10, 0x14, 0x00, 0x0d, 0xf0, 0x05, 0xb1];

/// Serializable PL011 register state for ARM64 snapshots.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pl011Snapshot {
    /// Integer baud rate divisor.
    pub ibrd: u32,
    /// Fractional baud rate divisor.
    pub fbrd: u32,
    /// Line control register.
    pub lcr_h: u32,
    /// Control register.
    pub cr: u32,
    /// Interrupt FIFO level select register.
    pub ifls: u32,
    /// Interrupt mask set/clear register.
    pub imsc: u32,
    /// Raw interrupt status register.
    pub ris: u32,
}

/// Minimal PL011 UART streaming TX bytes into a shared host writer.
pub struct Pl011Uart {
    sink: Arc<Mutex<Box<dyn Write + Send>>>,
    state: Pl011Snapshot,
}

impl Pl011Uart {
    /// Creates a new PL011 UART writing TX bytes to `sink`.
    pub fn new(sink: Arc<Mutex<Box<dyn Write + Send>>>) -> Self {
        Self {
            sink,
            state: Pl011Snapshot {
                cr: 0x0300, // TXE | RXE
                ..Pl011Snapshot::default()
            },
        }
    }

    /// Captures current PL011 register state.
    #[must_use]
    pub fn snapshot(&self) -> Pl011Snapshot {
        self.state
    }

    /// Restores PL011 register state from a snapshot.
    pub fn restore(&mut self, snap: Pl011Snapshot) {
        self.state = snap;
    }

    /// Handles an MMIO read at byte `offset` inside the 4 KiB PL011 window.
    pub fn read(&self, offset: u64, data: &mut [u8]) {
        let val: u32 = match offset {
            UARTDR => 0,
            UARTFR => UARTFR_TXFE | UARTFR_RXFE,
            UARTIBRD => self.state.ibrd,
            UARTFBRD => self.state.fbrd,
            UARTLCR_H => self.state.lcr_h,
            UARTCR => self.state.cr,
            UARTIFLS => self.state.ifls,
            UARTIMSC => self.state.imsc,
            UARTRIS => self.state.ris,
            UARTMIS => self.state.ris & self.state.imsc,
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

    /// Handles an MMIO write at byte `offset` inside the 4 KiB PL011 window.
    pub fn write(&mut self, offset: u64, data: &[u8]) {
        let mut buf = [0u8; 4];
        let n = data.len().min(4);
        buf[..n].copy_from_slice(&data[..n]);
        let val = u32::from_le_bytes(buf);

        match offset {
            UARTDR => {
                let byte = (val & 0xff) as u8;
                if let Ok(mut sink) = self.sink.lock() {
                    let _ = sink.write_all(&[byte]);
                }
            }
            UARTIBRD => self.state.ibrd = val,
            UARTFBRD => self.state.fbrd = val,
            UARTLCR_H => self.state.lcr_h = val,
            UARTCR => self.state.cr = val,
            UARTIFLS => self.state.ifls = val,
            UARTIMSC => self.state.imsc = val,
            UARTICR => self.state.ris &= !val,
            _ => {}
        }
    }
}
