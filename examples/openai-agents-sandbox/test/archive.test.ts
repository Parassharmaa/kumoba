import { describe, expect, it } from "vitest";
import { archiveReadLimit, validateWorkspaceArchive } from "../src/archive.ts";
import { tar } from "./tar.ts";

describe("validateWorkspaceArchive", () => {
  it("accepts files and directories", () => {
    expect(() =>
      validateWorkspaceArchive(
        tar([
          { name: "./src/", type: "5" },
          { name: "./src/a.py", body: "print(1)" },
        ]),
        undefined
      )
    ).not.toThrow();
  });

  it.each([
    ["an absolute name", [{ name: "/etc/passwd", body: "x" }], "escapes"],
    ["a parent segment", [{ name: "./a/../../x", body: "x" }], "escapes"],
    ["a symlink", [{ name: "./link", type: "2", linkname: "/etc" }], "link"],
    ["a hard link", [{ name: "./hard", type: "1", linkname: "/etc/passwd" }], "link"],
    [
      "a long name that escapes",
      [
        { name: "././@LongLink", type: "L", body: "../x\0" },
        { name: "./x", body: "x" },
      ],
      "escapes",
    ],
    [
      "a pax path that escapes",
      [
        { name: "./pax", type: "x", body: "16 path=../../x\n" },
        { name: "./x", body: "x" },
      ],
      "escapes",
    ],
  ])("refuses %s", (_name, members, message) => {
    expect(() => validateWorkspaceArchive(tar(members), undefined)).toThrow(message);
  });

  it("refuses an unreadable size and a cut-off archive", () => {
    const bytes = tar([{ name: "./a", body: "abc" }]);
    const bad = bytes.slice();
    bad.set(new TextEncoder().encode("zz"), 124);
    expect(() => validateWorkspaceArchive(bad, undefined)).toThrow("unreadable size");
    expect(() => validateWorkspaceArchive(bytes.subarray(0, 514), undefined)).toThrow("cut off");
    expect(() => validateWorkspaceArchive(bytes.subarray(0, 1024), undefined)).toThrow(
      "closing block"
    );
  });

  it("counts every member and byte against the limits", () => {
    const many = tar(Array.from({ length: 5 }, (_, i) => ({ name: `./f${i}`, body: "1234" })));
    expect(() => validateWorkspaceArchive(many, { maxMembers: 4 })).toThrow("more than 4 members");
    expect(() => validateWorkspaceArchive(many, { maxExtractedBytes: 19 })).toThrow("19 bytes");
    expect(() => validateWorkspaceArchive(many, { maxInputBytes: 100 })).toThrow("byte limit");
    expect(() =>
      validateWorkspaceArchive(many, { maxMembers: 5, maxExtractedBytes: 20 })
    ).not.toThrow();
  });

  it("reads up to the SDK default unless the limits say otherwise", () => {
    expect(archiveReadLimit(undefined)).toBe(1024 * 1024 * 1024);
    expect(archiveReadLimit(null)).toBe(1024 * 1024 * 1024);
    expect(archiveReadLimit({ maxInputBytes: 5 })).toBe(5);
    expect(archiveReadLimit({ maxInputBytes: null })).toBe(Number.MAX_SAFE_INTEGER);
  });
});
