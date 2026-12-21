import { mkdirSync, writeFileSync } from "node:fs";
import { setTimeout as sleep } from "node:timers/promises";
import { describe, expect, it, vi } from "vitest";
import { Kumoba } from "../src/index.js";
import { connectViewer } from "../src/view/client.js";
import { createDecoder } from "../src/view/decoder.js";

const live = process.env.KUMOBA_DESKTOP_LIVE === "1";

async function firstFrame(base: string, search = "") {
  const codec = await createDecoder();
  const url = new URL(`stream${search}`, base);
  url.protocol = "ws:";
  const socket = new WebSocket(url);
  socket.binaryType = "arraybuffer";
  try {
    return await new Promise<{ width: number; height: number; colours: number; watch: boolean }>(
      (resolve, reject) => {
        const timer = setTimeout(() => reject(new Error("the stream sent no frame")), 30_000);
        let size = { width: 0, height: 0 };
        let watch = false;
        socket.onerror = () => reject(new Error("the stream did not open"));
        let done = false;
        socket.onmessage = (event) => {
          if (done) return;
          const view = new DataView(event.data as ArrayBuffer);
          if (view.getUint8(0) === 1) {
            size = { width: view.getUint16(1, true), height: view.getUint16(3, true) };
            watch = (view.getUint8(7) & 2) !== 0;
            if (!codec.kv_open(size.width, size.height)) reject(new Error("unsupported size"));
            return;
          }
          if (view.getUint8(0) !== 2) return;
          clearTimeout(timer);
          done = true;
          const data = new Uint8Array(event.data as ArrayBuffer, 13);
          const input = codec.kv_input(data.byteLength);
          new Uint8Array(codec.memory.buffer, input, data.byteLength).set(data);
          if (!codec.kv_decode()) return reject(new Error("the first frame did not decode"));
          const start = codec.kv_pixels();
          const pixels = new Uint32Array(codec.memory.buffer, start, size.width * size.height);
          resolve({ ...size, colours: new Set(pixels).size, watch });
        };
      }
    );
  } finally {
    socket.close();
  }
}

describe.skipIf(!live)("default image desktop", () => {
  it("boots the default image, starts the desktop and takes a screenshot", async () => {
    const kumoba = Kumoba.fromEnv();
    await using sandbox = await kumoba.create({
      image: "default",
      cpu: 2,
      memoryMib: 2048,
      user: "kumoba",
    });

    const tools = await sandbox.run(
      "python3 --version && node --version && chromium --version && id -un"
    );
    expect(tools.ok, tools.stderr).toBe(true);
    expect(tools.stdout).toMatch(/Python 3/);
    expect(tools.stdout).toMatch(/\nv\d+\./);
    expect(tools.stdout).toMatch(/Chromium/);
    expect(tools.stdout.trim().endsWith("kumoba")).toBe(true);

    const started = await sandbox.desktop.start();
    expect(started).toMatchObject({
      xvfb: true,
      xfce4: true,
      x11vnc: true,
      novnc: true,
      view: true,
      painted: true,
    });
    await sandbox.files.write("/tmp/first.png", await sandbox.desktop.screenshot());
    const colours = await sandbox.run(
      `python3 -c 'from PIL import Image; print(len(Image.open("/tmp/first.png").convert("RGB").getcolors(1 << 24)))'`
    );
    expect(colours.ok, colours.stderr).toBe(true);
    expect(Number(colours.stdout.trim())).toBeGreaterThan(8);
    expect(await sandbox.desktop.display()).toEqual({ width: 1024, height: 768 });

    await sandbox.run("setsid xfce4-terminal >/dev/null 2>&1 &", { env: { DISPLAY: ":0" } });
    await sandbox.run("sleep 2");
    await sandbox.desktop.type("echo kumoba-desktop-ok\n");
    await sandbox.run("sleep 1");
    await sandbox.desktop.type("cho sdk-home-ok > /tmp/sdk-home");
    await sandbox.desktop.hotkey("ctrl+A");
    await sandbox.desktop.type("e");
    await sandbox.desktop.press("Enter");
    const home = await sandbox.run(
      "for _ in $(seq 20); do [ -s /tmp/sdk-home ] && break; sleep 0.5; done; cat /tmp/sdk-home"
    );
    expect(home.stdout).toBe("sdk-home-ok\n");
    await sandbox.desktop.type("echo sdk-arrow-ok > /tmp/sdk-arrowx1");
    await sandbox.desktop.press("ARROWLEFT");
    await sandbox.desktop.hotkey("BackSpace");
    await sandbox.desktop.hotkey("ENTER");
    const keyed = await sandbox.run(
      "for _ in $(seq 20); do [ -s /tmp/sdk-arrow1 ] && break; sleep 0.5; done; cat /tmp/sdk-arrow1"
    );
    expect(keyed.stdout).toBe("sdk-arrow-ok\n");

    const png = await sandbox.desktop.screenshot({ cursor: true });
    expect([...png.subarray(0, 4)]).toEqual([0x89, 0x50, 0x4e, 0x47]);
    if (process.env.KUMOBA_SCREENSHOT) writeFileSync(process.env.KUMOBA_SCREENSHOT, png);

    const jpeg = await sandbox.desktop.screenshot({ format: "jpeg", scale: 0.5, quality: 60 });
    expect(jpeg.length).toBeGreaterThan(0);
    expect(jpeg.length).toBeLessThan(png.length);

    const settled = await sandbox.desktop.screenshot({ settle: true });
    expect([...settled.subarray(0, 4)]).toEqual([0x89, 0x50, 0x4e, 0x47]);
    const settledJpeg = await sandbox.desktop.screenshot({ settle: true, format: "jpeg" });
    expect([...settledJpeg.subarray(0, 2)]).toEqual([0xff, 0xd8]);

    await sandbox.desktop.click(10, 10);
    expect(await sandbox.desktop.position()).toEqual({ x: 10, y: 10 });

    const { stateId } = await sandbox.desktop.uiTree();
    const moved = await sandbox.desktop.actions(
      [
        { kind: "move", x: 15, y: 20 },
        { kind: "move", x: 20, y: 25 },
      ],
      { stateId }
    );
    expect(moved).toEqual({ executed: 2, total: 2, stateId: null });
    await expect(sandbox.desktop.move(30, 30, { stateId })).rejects.toMatchObject({
      status: 409,
      code: "stale_state",
    });
    expect(await sandbox.desktop.position()).toEqual({ x: 20, y: 25 });

    const tree = await sandbox.desktop.accessibilityTree({ maxDepth: 3 });
    expect(tree.root).not.toBeNull();

    const vnc = await sandbox.desktop.liveView({ ttlSeconds: 60, viewer: "vnc" });
    expect(vnc.path).toMatch(/^\/v1\/preview\//);
    expect(vnc.viewer).toBe("vnc");

    const view = await sandbox.desktop.liveView({ ttlSeconds: 60 });
    expect(view.viewer).toBe("stream");
    expect(view.url, "the daemon needs a preview listener").not.toBeNull();
    const base = view.url ?? "";
    expect(await (await fetch(base)).text()).toContain("viewer.js");
    const frame = await firstFrame(base);
    expect(frame).toMatchObject({ width: 1024, height: 768, watch: false });
    expect(frame.colours).toBeGreaterThan(8);

    const watching = await sandbox.desktop.liveView({ ttlSeconds: 300, watchOnly: true });
    expect(watching.viewer).toBe("stream");
    expect(watching.path).not.toBe(view.path);
    const watched = watching.url ?? "";
    expect(await (await fetch(watched)).text()).toContain("viewer.js");
    expect(await firstFrame(watched)).toMatchObject({ width: 1024, watch: true });
    expect(await firstFrame(watched, "?token=guess")).toMatchObject({ watch: true });
    expect(await firstFrame(base)).toMatchObject({ width: 1024, watch: false });
    const again = await sandbox.desktop.liveView({ ttlSeconds: 60 });
    expect(await firstFrame(again.url ?? "")).toMatchObject({ watch: false });

    if (process.platform === "linux" && process.arch === "x64") {
      // Use Node's real WebSocket and the shipped decoder. Only the canvas
      // and animation callbacks need a DOM in this headless KVM test.
      const { Window } = await import("happy-dom");
      const window = new Window();
      vi.stubGlobal("document", window.document);
      vi.stubGlobal("ImageData", class {});
      vi.stubGlobal("requestAnimationFrame", window.requestAnimationFrame.bind(window));
      vi.stubGlobal("cancelAnimationFrame", window.cancelAnimationFrame.bind(window));
      const canvas = window.document.createElement("canvas") as unknown as HTMLCanvasElement;
      const url = new URL("stream", watched);
      url.protocol = "ws:";
      const connected = vi.fn();
      const closed = vi.fn();
      const viewer = connectViewer(canvas, url, {
        reconnect: true,
        onConnect: connected,
        onClose: closed,
      });
      try {
        await vi.waitFor(() => expect(connected).toHaveBeenCalledOnce(), { timeout: 30_000 });
        expect(viewer.watchOnly()).toBe(true);
        await sandbox.hibernate();
        await vi.waitFor(() => expect(connected).toHaveBeenCalledTimes(2), { timeout: 65_000 });
        expect(viewer.watchOnly()).toBe(true);
        expect(closed).not.toHaveBeenCalled();
        expect((await kumoba.events()).events).toContainEqual(
          expect.objectContaining({ sandboxId: sandbox.id, type: "resumed", reason: "preview" })
        );
      } finally {
        viewer.close();
        vi.unstubAllGlobals();
        await window.happyDOM.close();
      }
    }

    await sandbox.run("setsid exo-open --launch WebBrowser about:blank >/dev/null 2>&1 &", {
      env: { DISPLAY: ":0" },
    });
    const browser = await sandbox.run(
      "for _ in $(seq 150); do pgrep -u kumoba -x chromium >/dev/null && exit 0; sleep 0.2; done; exit 1"
    );
    expect(browser.ok, "the dock's web browser launcher did not start Chromium").toBe(true);
    await sandbox.run("pkill -u kumoba -x chromium || true");
  }, 600_000);

  it("starts the desktop at a chosen size and refuses another one while it runs", async () => {
    const kumoba = Kumoba.fromEnv();
    await using sandbox = await kumoba.create({
      image: "default",
      cpu: 2,
      memoryMib: 2048,
      user: "kumoba",
    });
    const started = await sandbox.desktop.start({ width: 1920, height: 1080 });
    expect(started).toMatchObject({ xvfb: true, painted: true, width: 1920, height: 1080 });
    const png = await sandbox.desktop.screenshot();
    expect([png.readUInt32BE(16), png.readUInt32BE(20)]).toEqual([1920, 1080]);
    const saved = process.env.KUMOBA_SCREENSHOT;
    if (saved) {
      writeFileSync(saved.replace(/\.png$/, "-1920x1080.png"), png);
      const frames = saved.replace(/\.png$/, "-frames");
      mkdirSync(frames, { recursive: true });
      await sandbox.run(
        "setsid exo-open --launch WebBrowser https://kumoba.dev >/dev/null 2>&1 &",
        {
          env: { DISPLAY: ":0" },
        }
      );
      for (let frame = 0; frame < 24; frame += 1) {
        const shot = await sandbox.desktop.screenshot();
        writeFileSync(`${frames}/${String(frame).padStart(3, "0")}.png`, shot);
        await sleep(400);
      }
    }
    const view = await sandbox.desktop.liveView({ ttlSeconds: 60 });
    expect(await firstFrame(view.url ?? "")).toMatchObject({ width: 1920, height: 1080 });
    await expect(sandbox.desktop.start({ width: 1280, height: 720 })).rejects.toMatchObject({
      status: 409,
      reason: "desktop_size",
      message: expect.stringContaining("running at 1920x1080"),
    });
    await expect(sandbox.desktop.start({ width: 1280 })).rejects.toMatchObject({
      code: "invalid_request",
    });
    expect(await sandbox.desktop.start({ width: 1920, height: 1080 })).toMatchObject({
      width: 1920,
    });
  }, 600_000);
});
