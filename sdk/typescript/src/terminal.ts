export const SHELL_PROTOCOL = "kumoba-shell.v1";

const DATA = 1;
const RESIZE = 2;
const EOF = 3;
const EXIT = 4;
const MAX_FRAME = 1024 * 1024;

export type Frame =
  | { type: "data"; data: Buffer }
  | { type: "resize"; rows: number; cols: number }
  | { type: "eof" }
  | { type: "exit"; code: number };

export function encodeFrame(frame: Frame): Buffer {
  let kind: number;
  let payload: Buffer;
  switch (frame.type) {
    case "data":
      kind = DATA;
      payload = frame.data;
      break;
    case "resize":
      kind = RESIZE;
      payload = Buffer.alloc(4);
      payload.writeUInt16BE(frame.rows, 0);
      payload.writeUInt16BE(frame.cols, 2);
      break;
    case "eof":
      kind = EOF;
      payload = Buffer.alloc(0);
      break;
    case "exit":
      kind = EXIT;
      payload = Buffer.alloc(4);
      payload.writeInt32BE(frame.code, 0);
      break;
  }
  const header = Buffer.alloc(5);
  header.writeUInt8(kind, 0);
  header.writeUInt32BE(payload.length, 1);
  return Buffer.concat([header, payload]);
}

export class FrameParser {
  private chunks: Buffer[] = [];
  private headIndex = 0;
  private headOffset = 0;
  private pendingBytes = 0;
  private headerKind = -1;
  private headerLength = 0;

  push(chunk: Buffer): Frame[] {
    if (chunk.length > 0) {
      this.chunks.push(chunk);
      this.pendingBytes += chunk.length;
    }
    const frames: Frame[] = [];
    while (this.pendingBytes >= 5) {
      if (this.headerKind < 0) {
        this.readHeader();
        if (this.headerLength > MAX_FRAME) {
          this.headerKind = -1;
          throw new Error("terminal frame too large");
        }
      }
      const length = this.headerLength;
      if (this.pendingBytes < 5 + length) break;
      const kind = this.headerKind;
      this.headerKind = -1;
      this.skip(5);
      if (kind === DATA) {
        frames.push({ type: "data", data: this.take(length, true) });
      } else if (kind === RESIZE && length === 4) {
        const payload = this.take(4, false);
        frames.push({
          type: "resize",
          rows: payload.readUInt16BE(0),
          cols: payload.readUInt16BE(2),
        });
      } else if (kind === EOF) {
        if (length > 0) this.skip(length);
        frames.push({ type: "eof" });
      } else if (kind === EXIT && length === 4) {
        const payload = this.take(4, false);
        frames.push({ type: "exit", code: payload.readInt32BE(0) });
      } else {
        this.skip(length);
        throw new Error("invalid terminal frame");
      }
    }
    this.compact();
    return frames;
  }

  private readHeader(): void {
    const head = this.chunks[this.headIndex] as Buffer;
    if (head.length - this.headOffset >= 5) {
      this.headerKind = head[this.headOffset] as number;
      this.headerLength = head.readUInt32BE(this.headOffset + 1);
      return;
    }
    let idx = this.headIndex;
    let off = this.headOffset;
    let b0 = 0;
    let b1 = 0;
    let b2 = 0;
    let b3 = 0;
    let b4 = 0;
    for (let i = 0; i < 5; i += 1) {
      let current = this.chunks[idx] as Buffer;
      while (off >= current.length) {
        idx += 1;
        off = 0;
        current = this.chunks[idx] as Buffer;
      }
      const byte = current[off] as number;
      off += 1;
      if (i === 0) b0 = byte;
      else if (i === 1) b1 = byte;
      else if (i === 2) b2 = byte;
      else if (i === 3) b3 = byte;
      else b4 = byte;
    }
    this.headerKind = b0;
    this.headerLength = ((b1 << 24) | (b2 << 16) | (b3 << 8) | b4) >>> 0;
  }

  private skip(count: number): void {
    let remaining = count;
    this.pendingBytes -= count;
    while (remaining > 0) {
      const head = this.chunks[this.headIndex] as Buffer;
      const available = head.length - this.headOffset;
      if (available > remaining) {
        this.headOffset += remaining;
        return;
      }
      remaining -= available;
      this.headIndex += 1;
      this.headOffset = 0;
    }
  }

  private take(length: number, copy: boolean): Buffer {
    if (length === 0) return Buffer.alloc(0);
    const head = this.chunks[this.headIndex] as Buffer;
    const available = head.length - this.headOffset;
    if (available >= length) {
      const slice = head.subarray(this.headOffset, this.headOffset + length);
      const out = copy ? Buffer.from(slice) : slice;
      this.pendingBytes -= length;
      if (available === length) {
        this.headIndex += 1;
        this.headOffset = 0;
      } else {
        this.headOffset += length;
      }
      return out;
    }
    const out = Buffer.allocUnsafe(length);
    let written = 0;
    this.pendingBytes -= length;
    while (written < length) {
      const current = this.chunks[this.headIndex] as Buffer;
      const count = Math.min(length - written, current.length - this.headOffset);
      current.copy(out, written, this.headOffset, this.headOffset + count);
      written += count;
      if (this.headOffset + count === current.length) {
        this.headIndex += 1;
        this.headOffset = 0;
      } else {
        this.headOffset += count;
      }
    }
    return out;
  }

  private compact(): void {
    if (this.pendingBytes === 0) {
      this.chunks.length = 0;
      this.headIndex = 0;
      this.headOffset = 0;
    } else if (this.headIndex >= 64 && this.headIndex * 2 >= this.chunks.length) {
      this.chunks = this.chunks.slice(this.headIndex);
      this.headIndex = 0;
    }
  }
}
