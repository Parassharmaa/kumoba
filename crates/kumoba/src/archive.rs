mod record;

use crate::{Error, Result};
use bytes::Bytes;
use record::Record;
use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io,
    os::{fd::AsRawFd, unix::fs::FileExt},
    path::Path,
};
use tokio::io::{AsyncRead, AsyncReadExt};

pub(crate) const MAGIC: &[u8; 16] = b"kumoba-sandbox\0\0";
pub(crate) const FORMAT: u32 = 1;
pub(crate) const MAX_MANIFEST_BYTES: u32 = 64 * 1024;
pub(crate) const MAX_DISK_BYTES: u64 = 16 << 40;
const RECORD_BYTES: usize = 16;
const DIGEST_BYTES: usize = 32;
const CHUNK: u64 = 1 << 20;
const WRITE_BATCH_BYTES: usize = 1 << 20;
const WRITE_BATCH_OPS: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[non_exhaustive]
pub struct ArchiveInfo {
    pub guest_protocol: u32,
    pub architecture: String,
    pub disk_bytes: u64,
    pub data_bytes: u64,
    pub vcpus: u8,
    pub memory_mib: u32,
    #[serde(default)]
    pub host: serde_json::Map<String, serde_json::Value>,
}

impl ArchiveInfo {
    fn check(&self) -> Result<()> {
        let refuse = |message: &str| Err(Error::InvalidInput(message.into()));
        if self.guest_protocol != kumoba_protocol::VERSION {
            return refuse("the archive is for another guest protocol version");
        }
        if self.architecture != std::env::consts::ARCH {
            return refuse("the archive is for another CPU architecture");
        }
        if self.disk_bytes == 0 || self.disk_bytes > MAX_DISK_BYTES {
            return refuse("the archive's disk size is out of range");
        }
        if !self.disk_bytes.is_multiple_of(512) {
            return refuse("the archive's disk size is not a whole number of 512-byte sectors");
        }
        if self.data_bytes > self.disk_bytes {
            return refuse("the archive holds more data than its disk");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Origin {
    Raw,
    Layer,
    Base,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Extent {
    pub offset: u64,
    pub length: u64,
    pub origin: Origin,
    pub at: u64,
}

pub(crate) fn data_runs(file: &File, start: u64, end: u64) -> io::Result<Vec<(u64, u64)>> {
    let seek = |offset: u64, whence: libc::c_int| -> io::Result<Option<u64>> {
        let at = libc::off_t::try_from(offset)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset exceeds off_t"))?;
        // SAFETY: `file` is a valid open file descriptor and `at`/`whence` are valid `lseek` arguments.
        let position = unsafe { libc::lseek(file.as_raw_fd(), at, whence) };
        if let Ok(position) = u64::try_from(position) {
            return Ok(Some(position));
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::ENXIO) => Ok(None),
            _ => Err(error),
        }
    };
    let mut runs = Vec::new();
    let mut offset = start;
    while offset < end {
        let data = match seek(offset, libc::SEEK_DATA) {
            Ok(Some(data)) => data,
            Ok(None) => break,
            Err(error) if error.raw_os_error() == Some(libc::EINVAL) && runs.is_empty() => {
                return Ok(vec![(start, end)]);
            }
            Err(error) => return Err(error),
        };
        if data >= end {
            break;
        }
        let hole = seek(data, libc::SEEK_HOLE)?.unwrap_or(end).min(end);
        if hole <= data {
            break;
        }
        runs.push((data, hole));
        offset = hole;
    }
    Ok(runs)
}

pub(crate) fn raw_extents(disk: &Path) -> io::Result<(u64, Vec<Extent>)> {
    let file = File::open(disk)?;
    let size = file.metadata()?.len();
    let extents = data_runs(&file, 0, size)?
        .into_iter()
        .map(|(start, end)| Extent {
            offset: start,
            length: end - start,
            origin: Origin::Raw,
            at: start,
        })
        .collect();
    Ok((size, extents))
}

pub(crate) fn layer_extents(layer: &Path, base: &Path) -> io::Result<(u64, Vec<Extent>)> {
    let runs = crate::layer::sources(layer, base)?;
    let base_file = File::open(base)?;
    let size = base_file.metadata()?.len();
    let mut extents = Vec::new();
    for (offset, length, source) in runs {
        match source {
            crate::layer::Source::Layer(at) => extents.push(Extent {
                offset,
                length,
                origin: Origin::Layer,
                at,
            }),
            crate::layer::Source::Base => {
                for (start, end) in data_runs(&base_file, offset, offset + length)? {
                    extents.push(Extent {
                        offset: start,
                        length: end - start,
                        origin: Origin::Base,
                        at: start,
                    });
                }
            }
        }
    }
    Ok((size, extents))
}

pub(crate) struct Files {
    pub raw: Option<File>,
    pub layer: Option<File>,
    pub base: Option<File>,
}

impl Files {
    fn of(&self, origin: Origin) -> io::Result<&File> {
        match origin {
            Origin::Raw => self.raw.as_ref(),
            Origin::Layer => self.layer.as_ref(),
            Origin::Base => self.base.as_ref(),
        }
        .ok_or_else(|| io::Error::other("the disk file of an extent is not open"))
    }
}

pub(crate) fn write(
    info: &ArchiveInfo,
    extents: &[Extent],
    files: &Files,
    mut send: impl FnMut(Bytes) -> io::Result<()>,
) -> Result<()> {
    let mut hash = Context::new(&SHA256);
    let mut emit = |bytes: Vec<u8>| -> io::Result<()> {
        hash.update(&bytes);
        send(Bytes::from(bytes))
    };
    let manifest = serde_json::to_vec(info)?;
    let length = u32::try_from(manifest.len())
        .ok()
        .filter(|length| *length <= MAX_MANIFEST_BYTES)
        .ok_or_else(|| {
            Error::InvalidInput("the sandbox's labels and settings are too large to export".into())
        })?;
    let mut head = MAGIC.to_vec();
    head.extend_from_slice(&FORMAT.to_be_bytes());
    head.extend_from_slice(&length.to_be_bytes());
    head.extend_from_slice(&manifest);
    emit(head)?;
    for extent in extents {
        let file = files.of(extent.origin)?;
        let mut record = extent.offset.to_be_bytes().to_vec();
        record.extend_from_slice(&extent.length.to_be_bytes());
        emit(record)?;
        let mut done = 0;
        while done < extent.length {
            let size = usize::try_from(CHUNK.min(extent.length - done))
                .map_err(|_| io::Error::other("chunk too large"))?;
            let mut buffer = vec![0u8; size];
            file.read_exact_at(&mut buffer, extent.at + done)?;
            done += buffer.len() as u64;
            emit(buffer)?;
        }
    }
    let mut end = info.disk_bytes.to_be_bytes().to_vec();
    end.extend_from_slice(&0u64.to_be_bytes());
    emit(end)?;
    drop(emit);
    send(Bytes::copy_from_slice(hash.finish().as_ref()))?;
    Ok(())
}

pub(crate) fn plan(
    directory: &Path,
    disk: crate::runtime::Disk,
    clean: bool,
    config: &crate::SandboxConfig,
    host: serde_json::Map<String, serde_json::Value>,
) -> Result<(ArchiveInfo, Vec<Extent>, Files)> {
    let (size, extents, files) = match disk {
        crate::runtime::Disk::Raw => {
            let raw = directory.join("root.raw");
            let (size, extents) = raw_extents(&raw)?;
            let files = Files {
                raw: Some(File::open(&raw)?),
                layer: None,
                base: None,
            };
            (size, extents, files)
        }
        crate::runtime::Disk::Layer => {
            let layer = directory.join(crate::layer::LAYER_FILE);
            let base = directory.join(crate::layer::BASE_FILE);
            if !clean {
                crate::layer::repair(&layer, &base)?;
            }
            let (size, extents) = layer_extents(&layer, &base)?;
            let files = Files {
                raw: None,
                layer: Some(File::open(&layer)?),
                base: Some(File::open(&base)?),
            };
            (size, extents, files)
        }
    };
    let info = ArchiveInfo {
        guest_protocol: kumoba_protocol::VERSION,
        architecture: std::env::consts::ARCH.into(),
        disk_bytes: size,
        data_bytes: extents.iter().map(|extent| extent.length).sum(),
        vcpus: config.vcpus,
        memory_mib: config.memory_mib,
        host,
    };
    let manifest = serde_json::to_vec(&info)?.len();
    if !u32::try_from(manifest).is_ok_and(|manifest| manifest <= MAX_MANIFEST_BYTES) {
        return Err(Error::InvalidInput(
            "the sandbox's labels and settings are too large to export".into(),
        ));
    }
    Ok((info, extents, files))
}

pub(crate) fn length(info: &ArchiveInfo, extents: &[Extent]) -> u64 {
    let manifest = serde_json::to_vec(info).map_or(0, |manifest| manifest.len() as u64);
    24 + manifest
        + (extents.len() as u64 + 1) * RECORD_BYTES as u64
        + info.data_bytes
        + DIGEST_BYTES as u64
}

fn damaged(message: &str) -> Error {
    Error::InvalidInput(format!("the sandbox archive is invalid: {message}"))
}

pub(crate) struct Reading<R> {
    reader: R,
    hash: Context,
    pub(crate) info: ArchiveInfo,
}

type WriteOp = (u64, usize, usize);
type RecycledBatch = (Vec<u8>, Vec<WriteOp>);

enum WriteCmd {
    Batch { buf: Vec<u8>, ops: Vec<WriteOp> },
    Sync,
}

struct DiskWriter {
    cmd_tx: Option<tokio::sync::mpsc::Sender<WriteCmd>>,
    recycle_rx: tokio::sync::mpsc::Receiver<RecycledBatch>,
    handle: tokio::task::JoinHandle<io::Result<()>>,
    buf: Vec<u8>,
    ops: Vec<WriteOp>,
    buffers_created: usize,
}

impl DiskWriter {
    fn spawn(file: File, disk_bytes: u64) -> Self {
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::channel::<WriteCmd>(2);
        let (recycle_tx, recycle_rx) = tokio::sync::mpsc::channel::<RecycledBatch>(2);
        let handle = tokio::task::spawn_blocking(move || -> io::Result<()> {
            file.set_len(disk_bytes)?;
            while let Some(cmd) = cmd_rx.blocking_recv() {
                match cmd {
                    WriteCmd::Batch { mut buf, mut ops } => {
                        for &(offset, start, len) in &ops {
                            file.write_all_at(&buf[start..start + len], offset)?;
                        }
                        buf.clear();
                        ops.clear();
                        let _ = recycle_tx.try_send((buf, ops));
                    }
                    WriteCmd::Sync => {
                        file.sync_all()?;
                        return Ok(());
                    }
                }
            }
            Ok(())
        });
        Self {
            cmd_tx: Some(cmd_tx),
            recycle_rx,
            handle,
            buf: Vec::with_capacity(WRITE_BATCH_BYTES),
            ops: Vec::with_capacity(256),
            buffers_created: 1,
        }
    }

    async fn flush(&mut self) -> bool {
        if self.ops.is_empty() {
            return true;
        }
        let next = if let Ok(recycled) = self.recycle_rx.try_recv() {
            recycled
        } else if self.buffers_created < 2 {
            self.buffers_created += 1;
            (
                Vec::with_capacity(WRITE_BATCH_BYTES),
                Vec::with_capacity(256),
            )
        } else if let Some(recycled) = self.recycle_rx.recv().await {
            recycled
        } else {
            return false;
        };
        let buf = std::mem::replace(&mut self.buf, next.0);
        let ops = std::mem::replace(&mut self.ops, next.1);
        let Some(tx) = &self.cmd_tx else {
            return false;
        };
        tx.send(WriteCmd::Batch { buf, ops }).await.is_ok()
    }

    async fn finish_and_sync(mut self) -> Result<()> {
        if self.flush().await
            && let Some(tx) = self.cmd_tx.take()
        {
            let _ = tx.send(WriteCmd::Sync).await;
        }
        self.cmd_tx = None;
        self.handle
            .await
            .map_err(|e| Error::Io(io::Error::other(e)))??;
        Ok(())
    }

    async fn abort(mut self) -> io::Result<()> {
        self.cmd_tx = None;
        self.handle.await.map_err(io::Error::other)?
    }
}

impl<R: AsyncRead + Unpin> Reading<R> {
    pub(crate) async fn start(reader: R) -> Result<Self> {
        let part = Self::part(reader).await?;
        part.info.check()?;
        Ok(part)
    }

    // The private transfer also carries non-sector-aligned files. Its caller
    // supplies a tighter per-file size bound before writing anything.
    pub(crate) async fn part(mut reader: R) -> Result<Self> {
        let mut hash = Context::new(&SHA256);
        let mut head = [0u8; 24];
        reader
            .read_exact(&mut head)
            .await
            .map_err(|_| damaged("it ends before its header"))?;
        if &head[..16] != MAGIC {
            return Err(damaged("it is not a kumoba sandbox archive"));
        }
        let format = u32::from_be_bytes(head[16..20].try_into().expect("four bytes"));
        if format != FORMAT {
            return Err(Error::InvalidInput(format!(
                "the sandbox archive uses format {format}; this kumoba reads format {FORMAT}"
            )));
        }
        let length = u32::from_be_bytes(head[20..24].try_into().expect("four bytes"));
        if length > MAX_MANIFEST_BYTES {
            return Err(damaged("its manifest is too large"));
        }
        let mut manifest = vec![0u8; usize::try_from(length).expect("manifest length fits")];
        reader
            .read_exact(&mut manifest)
            .await
            .map_err(|_| damaged("it ends inside its manifest"))?;
        hash.update(&head);
        hash.update(&manifest);
        let info: ArchiveInfo = serde_json::from_slice(&manifest)
            .map_err(|error| damaged(&format!("its manifest is unreadable: {error}")))?;
        Ok(Self { reader, hash, info })
    }

    pub(crate) async fn copy_into(self, disk: &Path) -> Result<()> {
        let mut reader = self.copy_part(disk).await?;
        let mut extra = [0u8; 1];
        if reader.read(&mut extra).await? != 0 {
            return Err(damaged("it has bytes after its checksum"));
        }
        Ok(())
    }

    async fn read_extents(&mut self, writer: &mut DiskWriter) -> Result<bool> {
        let mut next = 0u64;
        let mut data = 0u64;
        loop {
            let mut record = [0u8; RECORD_BYTES];
            self.reader
                .read_exact(&mut record)
                .await
                .map_err(|_| damaged("it ends before its last record"))?;
            self.hash.update(&record);
            let offset = u64::from_be_bytes(record[..8].try_into().expect("eight bytes"));
            let length = u64::from_be_bytes(record[8..].try_into().expect("eight bytes"));
            let end = match record::verdict(
                self.info.disk_bytes,
                self.info.data_bytes,
                next,
                data,
                offset,
                length,
            ) {
                Record::Last => break,
                Record::Data { end, data: total } => {
                    data = total;
                    end
                }
                Record::MalformedLast => return Err(damaged("its last record is malformed")),
                Record::TooLittleData => {
                    return Err(damaged("it holds less data than its manifest says"));
                }
                Record::BeyondDisk => return Err(damaged("a record lies beyond the disk")),
                Record::Overlapping => {
                    return Err(damaged("records overlap or are out of order"));
                }
                Record::TooMuchData => {
                    return Err(damaged("it holds more data than its manifest says"));
                }
            };
            let mut at = offset;
            while at < end {
                let space = WRITE_BATCH_BYTES.saturating_sub(writer.buf.len());
                if space == 0 || writer.ops.len() >= WRITE_BATCH_OPS {
                    if !writer.flush().await {
                        return Ok(false);
                    }
                    continue;
                }
                let max_step = CHUNK.min(space as u64);
                let size = usize::try_from(max_step.min(end - at)).expect("chunk fits");
                let start = writer.buf.len();
                writer.buf.resize(start + size, 0);
                self.reader
                    .read_exact(&mut writer.buf[start..start + size])
                    .await
                    .map_err(|_| damaged("it ends inside a record"))?;
                self.hash.update(&writer.buf[start..start + size]);
                writer.ops.push((at, start, size));
                at += size as u64;
            }
            next = end;
        }
        Ok(true)
    }

    pub(crate) async fn copy_part(mut self, disk: &Path) -> Result<R> {
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .open(disk)
            .await?
            .into_std()
            .await;
        let mut writer = DiskWriter::spawn(file, self.info.disk_bytes);
        match self.read_extents(&mut writer).await {
            Ok(true) => {}
            Ok(false) => {
                writer.abort().await?;
                return Err(Error::Io(io::Error::other("archive writer stopped early")));
            }
            Err(error) => {
                let _ = writer.abort().await;
                return Err(error);
            }
        }
        let mut digest = [0u8; DIGEST_BYTES];
        if self.reader.read_exact(&mut digest).await.is_err() {
            let _ = writer.abort().await;
            return Err(damaged("it ends before its checksum"));
        }
        if digest[..] != *self.hash.finish().as_ref() {
            let _ = writer.abort().await;
            return Err(damaged("its checksum does not match its contents"));
        }
        writer.finish_and_sync().await?;
        Ok(self.reader)
    }
}

#[cfg(test)]
mod tests;
