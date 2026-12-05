export type TarMember = { name: string; type?: string; body?: string; linkname?: string };

function put(header: Uint8Array, offset: number, text: string): void {
  header.set(new TextEncoder().encode(text), offset);
}

export function tar(members: TarMember[]): Uint8Array {
  const blocks: Uint8Array[] = [];
  for (const member of members) {
    const body = new TextEncoder().encode(member.body ?? "");
    const header = new Uint8Array(512);
    put(header, 0, member.name);
    put(header, 100, "0000644\0");
    put(header, 124, `${body.byteLength.toString(8).padStart(11, "0")}\0`);
    put(header, 156, member.type ?? "0");
    put(header, 157, member.linkname ?? "");
    put(header, 257, "ustar\0");
    blocks.push(header);
    const padded = new Uint8Array(Math.ceil(body.byteLength / 512) * 512);
    padded.set(body);
    blocks.push(padded);
  }
  blocks.push(new Uint8Array(1024));
  const out = new Uint8Array(blocks.reduce((sum, block) => sum + block.byteLength, 0));
  let offset = 0;
  for (const block of blocks) {
    out.set(block, offset);
    offset += block.byteLength;
  }
  return out;
}
