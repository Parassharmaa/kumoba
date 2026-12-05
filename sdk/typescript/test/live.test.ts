import { describe, expect, it } from "vitest";
import { Kumoba } from "../src/index.js";

const live = process.env.KUMOBA_LIVE === "1";
const image = process.env.KUMOBA_TEST_IMAGE_NAME ?? "test";

describe.skipIf(!live)("against a real kumobad", () => {
  it("boots, runs commands, moves files, exposes a port and cleans up", async () => {
    const kumoba = Kumoba.fromEnv();
    expect(await kumoba.images()).toContain(image);

    await using sandbox = await kumoba.create({
      image,
      cpu: 1,
      memoryMib: 512,
      network: "blocked",
    });
    expect(sandbox.state).toBe("started");

    const hello = await sandbox.run("echo hello; echo oops >&2; exit 3");
    expect(hello).toMatchObject({ stdout: "hello\n", stderr: "oops\n", exitCode: 3, ok: false });

    const argv = await sandbox.run(["uname", "-s"]);
    expect(argv.stdout.trim()).toBe("Linux");

    const asUser = await sandbox.run("id -un; pwd", { user: "kumoba", cwd: "/home/kumoba" });
    expect(asUser.stdout).toBe("kumoba\n/home/kumoba\n");

    const seen: string[] = [];
    const streamed = await sandbox.run("for i in 1 2 3; do echo $i; done", {
      onStdout: (text) => seen.push(text),
    });
    expect(seen.join("")).toBe("1\n2\n3\n");
    expect(streamed.ok).toBe(true);

    const slow = await sandbox.run("sleep 30", { timeoutMs: 500 });
    expect(slow.timedOut).toBe(true);

    const bytes = Buffer.alloc(2_500_000, 7);
    await sandbox.files.write("/workspace/up/nested/blob", bytes);
    expect((await sandbox.files.read("/workspace/up/nested/blob")).equals(bytes)).toBe(true);
    expect(await sandbox.files.list("/workspace/up/nested")).toEqual([
      { name: "blob", kind: "file", size: bytes.length },
    ]);
    expect(await sandbox.files.exists("/workspace/up/nested/blob")).toBe(true);

    await sandbox.files.write("/home/kumoba/made/by/user.txt", "mine", { user: "kumoba" });
    const owners = await sandbox.run(
      "stat -c %U /home/kumoba/made /home/kumoba/made/by /home/kumoba/made/by/user.txt"
    );
    expect(owners.stdout).toBe("kumoba\nkumoba\nkumoba\n");
    await expect(
      sandbox.files.write("/root/denied/x.txt", "no", { user: "kumoba" })
    ).rejects.toMatchObject({ code: "guest_error" });
    expect(await sandbox.files.exists("/root/denied")).toBe(false);

    await sandbox.run(
      'for n in $(seq 1 40); do echo "g$n:x:$((4600 + n)):kumoba"; done >> /etc/group && mkdir /shared && echo secret > /shared/secret.txt && chown root:4640 /shared /shared/secret.txt && chmod 770 /shared && chmod 640 /shared/secret.txt'
    );
    const asMember = { user: "kumoba" };
    expect((await sandbox.run("cat /shared/secret.txt", asMember)).stdout).toBe("secret\n");
    await sandbox.files.write("/shared/team/a.txt", "team", asMember);
    expect(await sandbox.files.readText("/shared/team/a.txt", asMember)).toBe("team");
    expect(await sandbox.files.readText("/shared/secret.txt", asMember)).toBe("secret\n");
    expect((await sandbox.files.list("/shared", asMember)).map((entry) => entry.name)).toEqual([
      "secret.txt",
      "team",
    ]);
    const asOutsider = { user: "nobody" };
    for (const attempt of [
      () => sandbox.files.write("/shared/b.txt", "no", asOutsider),
      () => sandbox.files.read("/shared/secret.txt", asOutsider),
      () => sandbox.files.list("/shared", asOutsider),
    ]) {
      await expect(attempt()).rejects.toMatchObject({ code: "guest_error" });
    }
    await sandbox.files.remove("/workspace/up");
    expect(await sandbox.files.exists("/workspace/up")).toBe(false);

    await sandbox.run(
      "echo preview-ok > /workspace/index.html && setsid /usr/local/bin/http-fixture >/dev/null 2>&1 & while [ ! -f /workspace/http-ready ]; do sleep 0.1; done"
    );
    const link = await sandbox.expose(8080, { ttlSeconds: 60 });
    expect(link.path).toMatch(/^\/v1\/preview\/.+\/$/);
    expect(link.url, "the daemon needs a preview listener").not.toBeNull();
    const response = await fetch(`${link.url ?? ""}index.html`);
    expect(await response.text()).toContain("preview-ok");

    await sandbox.stop();
    expect(sandbox.state).toBe("stopped");
    await sandbox.start();
    expect((await sandbox.run("echo back")).stdout).toBe("back\n");
    const id = sandbox.id;
    await sandbox.delete();
    expect(await kumoba.find(id)).toBeUndefined();
  }, 120_000);
});
